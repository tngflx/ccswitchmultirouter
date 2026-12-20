//! One admission queue per provider target. Only session identifiers and wakeups
//! are queued. Request bodies stay with their original forwarding futures.
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{timeout_at, Instant};

/// Adaptive Codex route budgets start with one known-safe slot. The configured
/// `maxInFlight` value is a ceiling, not an assumed upstream account capacity.
const ADAPTIVE_INITIAL_LIMIT: usize = 1;
/// Probe upward only after a sustained run of completed streams.
const ADAPTIVE_INCREASE_SUCCESSES: u32 = 6;
const ADAPTIVE_INCREASE_WINDOW: Duration = Duration::from_secs(120);
/// Repeated capacity pressure widens the next probe window, up to 4x the
/// baseline, so a ceiling above the learned provider capacity cannot trigger
/// a new probe/cooldown cycle every two minutes.
const ADAPTIVE_PROBE_BACKOFF_MAX_EXPONENT: u32 = 2;

fn adaptive_probe_window(capacity_downgrades: u64) -> Duration {
    let exponent = capacity_downgrades
        .saturating_sub(1)
        .min(u64::from(ADAPTIVE_PROBE_BACKOFF_MAX_EXPONENT)) as u32;
    ADAPTIVE_INCREASE_WINDOW.saturating_mul(1u32 << exponent)
}

#[derive(Default)]
pub(super) struct SessionGate {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Current effective adaptive limit, always between 1 and `ceiling`.
    limit: usize,
    /// Configured `maxInFlight` ceiling from provider traffic policy.
    ceiling: usize,
    adaptive_budget: bool,
    success_streak: u32,
    success_window_started: Option<Instant>,
    probe_ups: u64,
    capacity_downgrades: u64,
    wait_budget_ms: u64,
    used: usize,
    active: HashMap<Arc<str>, usize>,
    waiting: VecDeque<Family>,
    mean_hold: Option<Duration>,
}

struct Waiter {
    ticket: Arc<Notify>,
    enqueued_at: Instant,
    wait_budget_ms: u64,
}

struct Family {
    session: Arc<str>,
    queue: VecDeque<Waiter>,
}

/// Bounded, identifier-free operational view of one route admission gate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionGateSnapshot {
    pub active: usize,
    pub effective_limit: usize,
    pub ceiling: usize,
    pub waiting: usize,
    pub oldest_wait_ms: Option<u64>,
    pub wait_budget_ms: u64,
    pub near_timeout: bool,
    pub probe_ups: u64,
    pub capacity_downgrades: u64,
}

/// Before selection this guard cancels a waiter. After selection it releases
/// the slot, even if the client disconnects before polling its notification.
pub(crate) struct AdmissionPermit {
    gate: Arc<SessionGate>,
    session: Arc<str>,
    ticket: Arc<Notify>,
    started: Option<Instant>,
}

impl SessionGate {
    pub(super) async fn acquire(
        self: &Arc<Self>,
        session: &str,
        limit: usize,
        max_wait: Duration,
        adaptive: bool,
        adaptive_budget: bool,
    ) -> Option<AdmissionPermit> {
        let mut permit = AdmissionPermit {
            gate: self.clone(),
            session: Arc::from(session),
            ticket: Arc::new(Notify::new()),
            started: None,
        };
        let deadline = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.configure_budget(limit, adaptive_budget);
            // Keep at least one minute for delivery within the default Codex
            // event window. A long observed service time warrants more room.
            let wait = if adaptive {
                let reserve = state
                    .mean_hold
                    .unwrap_or_default()
                    .clamp(Duration::from_secs(60), Duration::from_secs(180));
                max_wait.min(Duration::from_secs(300) - reserve)
            } else {
                max_wait
            };
            let wait_budget_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX).max(1);
            state.wait_budget_ms = wait_budget_ms;
            let now = Instant::now();
            let waiter = Waiter {
                ticket: permit.ticket.clone(),
                enqueued_at: now,
                wait_budget_ms,
            };
            if let Some(family) = state
                .waiting
                .iter_mut()
                .find(|f| f.session == permit.session)
            {
                family.queue.push_back(waiter);
            } else {
                state.waiting.push_back(Family {
                    session: permit.session.clone(),
                    queue: VecDeque::from([waiter]),
                });
            }
            state.dispatch();
            now + wait
        };
        timeout_at(deadline, permit.ticket.notified()).await.ok()?;
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        permit.started = Some(now);
        Some(permit)
    }

    /// Record a semantically completed upstream stream. Repeated clean streams
    /// inside the observation window allow one additional safe slot to be
    /// probed, up to the configured ceiling.
    pub(super) fn record_successful_stream(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.adaptive_budget || state.limit >= state.ceiling {
            return;
        }
        let now = Instant::now();
        let window_started = *state.success_window_started.get_or_insert(now);
        state.success_streak = state.success_streak.saturating_add(1);
        let required_window = adaptive_probe_window(state.capacity_downgrades);
        if state.success_streak < ADAPTIVE_INCREASE_SUCCESSES
            || now.duration_since(window_started) < required_window
        {
            return;
        }
        state.limit = (state.limit + 1).min(state.ceiling);
        state.success_streak = 0;
        state.success_window_started = None;
        state.probe_ups = state.probe_ups.saturating_add(1);
        state.dispatch();
    }

    /// A provider concurrency rejection proves the current probe was too high.
    /// Reduce the shared budget immediately and restart the success window.
    pub(super) fn record_capacity_pressure(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.limit == 0 {
            return;
        }
        state.limit = state.limit.saturating_sub(1).max(1);
        state.success_streak = 0;
        state.success_window_started = None;
        state.capacity_downgrades = state.capacity_downgrades.saturating_add(1);
    }

    pub(super) fn snapshot(&self) -> SessionGateSnapshot {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut waiting = 0usize;
        let mut oldest: Option<Instant> = None;
        let mut near_timeout = false;
        for family in &state.waiting {
            waiting = waiting.saturating_add(family.queue.len());
            for waiter in &family.queue {
                oldest = Some(match oldest {
                    Some(current) if current <= waiter.enqueued_at => current,
                    _ => waiter.enqueued_at,
                });
                let waited = u64::try_from(
                    now.saturating_duration_since(waiter.enqueued_at)
                        .as_millis(),
                )
                .unwrap_or(u64::MAX);
                near_timeout |= waiter.wait_budget_ms > 0
                    && waited.saturating_mul(4) >= waiter.wait_budget_ms.saturating_mul(3);
            }
        }
        let oldest_wait_ms = oldest.map(|started| {
            u64::try_from(now.saturating_duration_since(started).as_millis()).unwrap_or(u64::MAX)
        });
        SessionGateSnapshot {
            active: state.used,
            effective_limit: state.limit,
            ceiling: state.ceiling,
            waiting,
            oldest_wait_ms,
            wait_budget_ms: state.wait_budget_ms,
            near_timeout,
            probe_ups: state.probe_ups,
            capacity_downgrades: state.capacity_downgrades,
        }
    }

    pub(super) fn effective_limit(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).limit
    }
}

impl State {
    fn configure_budget(&mut self, ceiling: usize, adaptive_budget: bool) {
        let ceiling = ceiling.max(1);
        let changed = self.ceiling != ceiling || self.adaptive_budget != adaptive_budget;
        self.ceiling = ceiling;
        self.adaptive_budget = adaptive_budget;
        if self.limit == 0 {
            self.limit = if adaptive_budget {
                ADAPTIVE_INITIAL_LIMIT.min(ceiling)
            } else {
                ceiling
            };
            return;
        }
        if changed {
            self.limit = if adaptive_budget {
                self.limit.clamp(1, ceiling)
            } else {
                ceiling
            };
            self.success_streak = 0;
            self.success_window_started = None;
        }
    }

    fn dispatch(&mut self) {
        while self.used < self.limit && !self.waiting.is_empty() {
            // Round robin between families, FIFO within each. Only allow a
            // second concurrent request if nobody is waiting for a first slot.
            let index = self
                .waiting
                .iter()
                .position(|family| !self.active.contains_key(&family.session))
                .unwrap_or(0);
            let mut family = self.waiting.remove(index).expect("nonempty queue");
            let waiter = family.queue.pop_front().expect("nonempty family");
            self.used += 1;
            *self.active.entry(family.session.clone()).or_default() += 1;
            if !family.queue.is_empty() {
                self.waiting.push_back(family);
            }
            waiter.ticket.notify_one();
        }
    }

    fn cancel_waiter(&mut self, permit: &AdmissionPermit) -> bool {
        let Some(index) = self
            .waiting
            .iter()
            .position(|f| f.session == permit.session)
        else {
            return false;
        };
        let queue = &mut self.waiting[index].queue;
        let Some(waiter) = queue
            .iter()
            .position(|waiter| Arc::ptr_eq(&waiter.ticket, &permit.ticket))
        else {
            return false;
        };
        queue.remove(waiter);
        if queue.is_empty() {
            self.waiting.remove(index);
        }
        true
    }
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(start) = self.started {
            let elapsed = start.elapsed().min(Duration::from_secs(300));
            state.mean_hold = Some(
                state
                    .mean_hold
                    .map_or(elapsed, |old| (old * 3 + elapsed) / 4),
            );
        } else if state.cancel_waiter(self) {
            return;
        }
        state.used -= 1;
        let count = state.active.get_mut(&self.session).expect("slot owner");
        *count -= 1;
        if *count == 0 {
            state.active.remove(&self.session);
        }
        state.dispatch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;

    #[tokio::test(start_paused = true)]
    async fn round_robin_prefers_idle_families_and_cleans_up_cancelled_handoffs() {
        let gate = Arc::new(SessionGate::default());
        let acquire = |session| gate.acquire(session, 2, Duration::from_secs(60), false, false);
        let first = acquire("busy").await.unwrap();
        let second = acquire("busy").await.unwrap();
        let mut child = Box::pin(acquire("busy"));
        let mut other = Box::pin(acquire("other"));
        let mut last = Box::pin(acquire("last"));
        assert!(poll!(&mut child).is_pending());
        assert!(poll!(&mut other).is_pending());
        assert!(poll!(&mut last).is_pending());
        drop(first);
        assert!(poll!(&mut child).is_pending());
        assert!(poll!(&mut last).is_pending());
        // The selected session disappears between notification and its next poll.
        drop(other);
        let last = last.await.unwrap();
        assert!(poll!(&mut child).is_pending());
        drop(second);
        drop(child.await.unwrap());
        drop(last);
        let state = gate.state.lock().unwrap();
        assert!(state.active.is_empty() && state.waiting.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_timeouts_cancel_waiters_and_late_releases_cannot_revive_them() {
        let gate = Arc::new(SessionGate::default());
        let first = gate
            .acquire("a", 1, Duration::from_secs(1), false, false)
            .await
            .unwrap();
        let waiter = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.acquire("b", 1, Duration::from_millis(100), false, false)
                    .await
            }
        });
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(waiter.await.unwrap().is_none());
        assert!(gate.state.lock().unwrap().waiting.is_empty());
        drop(first);
        assert!(gate
            .acquire("c", 1, Duration::from_secs(1), false, false)
            .await
            .is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn observed_long_streams_reserve_delivery_time_for_the_next_client() {
        let gate = Arc::new(SessionGate::default());
        let limit = Duration::from_secs(240);
        let first = gate.acquire("a", 1, limit, true, false).await.unwrap();
        tokio::time::advance(Duration::from_secs(100)).await;
        drop(first);
        let _busy = gate.acquire("b", 1, limit, true, false).await.unwrap();
        let start = Instant::now();
        assert!(gate.acquire("c", 1, limit, true, false).await.is_none());
        assert_eq!(start.elapsed(), Duration::from_secs(200));
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_budget_starts_with_one_slot_and_probes_after_sustained_successes() {
        let gate = Arc::new(SessionGate::default());
        let acquire = |session| gate.acquire(session, 2, Duration::from_secs(60), false, true);
        let first = acquire("a").await.unwrap();
        let mut second = Box::pin(acquire("b"));
        assert!(poll!(&mut second).is_pending());
        assert_eq!(gate.effective_limit(), ADAPTIVE_INITIAL_LIMIT);
        drop(first);
        let second = second.await.unwrap();
        drop(second);

        for index in 0..ADAPTIVE_INCREASE_SUCCESSES {
            if index == 1 {
                tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
            }
            gate.record_successful_stream();
        }
        assert_eq!(gate.effective_limit(), 2);
        let _first = acquire("a").await.unwrap();
        let _second = acquire("b").await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_reports_live_pressure_probe_and_capacity_history() {
        let gate = Arc::new(SessionGate::default());
        let acquire = |session| gate.acquire(session, 2, Duration::from_secs(60), false, true);
        let first = acquire("a").await.unwrap();
        let mut waiting = Box::pin(acquire("b"));
        assert!(poll!(&mut waiting).is_pending());
        tokio::time::advance(Duration::from_millis(46_000)).await;
        let snapshot = gate.snapshot();
        assert_eq!(snapshot.active, 1);
        assert_eq!(snapshot.effective_limit, 1);
        assert_eq!(snapshot.ceiling, 2);
        assert_eq!(snapshot.waiting, 1);
        assert!(snapshot.oldest_wait_ms.is_some_and(|ms| ms >= 46_000));
        assert_eq!(snapshot.wait_budget_ms, 60_000);
        assert!(snapshot.near_timeout);
        assert_eq!(snapshot.probe_ups, 0);
        assert_eq!(snapshot.capacity_downgrades, 0);

        drop(first);
        let second = waiting.await.unwrap();
        drop(second);
        gate.record_successful_stream();
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        for _ in 1..ADAPTIVE_INCREASE_SUCCESSES {
            gate.record_successful_stream();
        }
        gate.record_capacity_pressure();
        let snapshot = gate.snapshot();
        assert_eq!(snapshot.active, 0);
        assert_eq!(snapshot.effective_limit, 1);
        assert_eq!(snapshot.waiting, 0);
        assert_eq!(snapshot.oldest_wait_ms, None);
        assert!(!snapshot.near_timeout);
        assert_eq!(snapshot.probe_ups, 1);
        assert_eq!(snapshot.capacity_downgrades, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_pressure_reduces_the_budget_and_restarts_the_probe_window() {
        let gate = Arc::new(SessionGate::default());
        let acquire = |session| gate.acquire(session, 2, Duration::from_secs(60), false, true);
        let first = acquire("a").await.unwrap();
        drop(first);
        gate.record_successful_stream();
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        for _ in 1..ADAPTIVE_INCREASE_SUCCESSES {
            gate.record_successful_stream();
        }
        assert_eq!(gate.effective_limit(), 2);

        gate.record_capacity_pressure();
        assert_eq!(gate.effective_limit(), 1);
        let held = acquire("a").await.unwrap();
        let mut blocked = Box::pin(gate.acquire("b", 2, Duration::from_secs(5), false, true));
        assert!(poll!(&mut blocked).is_pending());
        drop(held);
        assert!(blocked.await.is_some());

        // A single success is not enough to re-probe after pressure.
        gate.record_successful_stream();
        assert_eq!(gate.effective_limit(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_capacity_pressure_extends_the_probe_window() {
        let gate = Arc::new(SessionGate::default());
        let acquire = |session| gate.acquire(session, 2, Duration::from_secs(60), false, true);
        let first = acquire("a").await.unwrap();
        drop(first);
        gate.record_successful_stream();
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        for _ in 1..ADAPTIVE_INCREASE_SUCCESSES {
            gate.record_successful_stream();
        }
        assert_eq!(gate.effective_limit(), 2);

        // The first pressure still uses the baseline probe window.
        gate.record_capacity_pressure();
        assert_eq!(gate.effective_limit(), 1);
        gate.record_successful_stream();
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        for _ in 1..ADAPTIVE_INCREASE_SUCCESSES {
            gate.record_successful_stream();
        }
        assert_eq!(gate.effective_limit(), 2);

        // Repeated pressure requires two consecutive baseline windows.
        gate.record_capacity_pressure();
        assert_eq!(gate.effective_limit(), 1);
        gate.record_successful_stream();
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        for _ in 1..ADAPTIVE_INCREASE_SUCCESSES {
            gate.record_successful_stream();
        }
        assert_eq!(gate.effective_limit(), 1);
        tokio::time::advance(ADAPTIVE_INCREASE_WINDOW).await;
        gate.record_successful_stream();
        assert_eq!(gate.effective_limit(), 2);
    }
}
