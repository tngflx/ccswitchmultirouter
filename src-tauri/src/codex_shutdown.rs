//! Coordinates a one-shot shutdown from live Desktop and proxy evidence.

#[cfg(target_os = "windows")]
mod windows;

use crate::database::ProviderRevision;
use crate::process_identity::ProcessIdentity;
use crate::proxy::codex_turn_recovery::{shutdown_recovery_evidence, ShutdownRecoveryEvidence};
use crate::proxy::ProxyError;
use crate::settings::StreamRetryMode;
use crate::AppState;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(8);
const QUIET_PERIOD: Duration = Duration::from_secs(5);
const SHUTDOWN_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_OBSERVATION_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    Disarmed,
    Waiting,
    Countdown,
    Requesting,
    PreviewComplete,
    ShutdownRequested,
    Canceled,
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ShutdownMode {
    Recovery,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Blocker {
    Checking,
    SessionCoverage,
    RunningSessions,
    ExternalCodex,
    ProxyBusy,
    RecoveryPending,
    RecoveryUncertain,
    RecoveryNotExhausted,
    RecoveryTurnMismatch,
    NoExhaustedRecovery,
    RetryConfiguration,
    ShutdownInProgress,
    ShutdownAbandoned,
    WindowsSessionUnknown,
    ActivityChanged,
    NoObservedSessions,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShutdownStatus {
    phase: Phase,
    mode: ShutdownMode,
    dry_run: bool,
    seconds_remaining: Option<u64>,
    blockers: Vec<Blocker>,
    attempts: u32,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exhausted_turns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_in_flight: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RetryPolicy {
    mode: StreamRetryMode,
    continuation_budget: u32,
    unlimited_reconnects: bool,
    capacity_retry: bool,
    capacity_max_wait: Option<u64>,
    failover: bool,
    max_retries: u32,
    provider_revision: Option<ProviderRevision>,
}

impl RetryPolicy {
    async fn read(app: &AppState) -> Option<Self> {
        let proxy = app.db.get_proxy_config_for_app("codex").await.ok()?;
        let settings = crate::settings::get_settings();
        Some(Self {
            mode: settings.stream_retry_mode_effective(),
            continuation_budget: settings.stream_recovery_budget(),
            unlimited_reconnects: settings.stream_retry_unlimited_reconnects_effective(),
            capacity_retry: proxy.capacity_retry_enabled,
            capacity_max_wait: settings.capacity_retry_max_wait_secs,
            failover: proxy.auto_failover_enabled,
            max_retries: proxy.max_retries,
            provider_revision: Some(app.db.provider_revision().ok()?),
        })
    }

    fn has_bounded_recovery(&self) -> bool {
        self.mode == StreamRetryMode::Aggressive
            && self.continuation_budget > 0
            && self.capacity_retry
            && !self.unlimited_reconnects
            && !self.failover
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Evidence {
    mode: ShutdownMode,
    revision: String,
    exhausted_turns: Vec<(String, String, u32)>,
    observed_threads: usize,
    all_threads_terminal: bool,
    pending_work: bool,
    terminal_failures: usize,
    desktops: Vec<ProcessIdentity>,
    proxy_generation: u64,
    policy: RetryPolicy,
}

impl Evidence {
    fn attempts(&self) -> u32 {
        self.exhausted_turns
            .iter()
            .fold(0u32, |total, (_, _, attempts)| {
                total.saturating_add(*attempts)
            })
    }
}

type Sample = Result<Evidence, Vec<Blocker>>;

#[derive(Debug)]
struct QuietPeriod {
    evidence: Evidence,
    since: Instant,
}

struct Armed {
    generation: u64,
    mode: ShutdownMode,
    countdown: Duration,
    quiet: Option<QuietPeriod>,
    deadline: Option<Instant>,
}

struct ShutdownRequestMonitor {
    generation: u64,
    deadline: Instant,
    session_end_observed: bool,
}

impl ShutdownRequestMonitor {
    fn new(generation: u64, now: Instant) -> Self {
        Self {
            generation,
            deadline: now + SHUTDOWN_OBSERVATION_TIMEOUT,
            session_end_observed: false,
        }
    }

    fn observe(
        &mut self,
        state: &mut CoordinatorState,
        session_is_ending: bool,
        now: Instant,
    ) -> bool {
        if state.closing
            || state.generation != self.generation
            || state.status.phase != Phase::ShutdownRequested
        {
            return false;
        }
        if session_is_ending {
            self.session_end_observed = true;
            return true;
        }
        if self.session_end_observed || now >= self.deadline {
            state.finish(Phase::Canceled, vec![Blocker::ShutdownAbandoned]);
            return false;
        }
        true
    }
}

struct CoordinatorState {
    generation: u64,
    armed: Option<Armed>,
    status: ShutdownStatus,
    closing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Wait,
    Done,
    RequestShutdown,
}

impl CoordinatorState {
    fn new(supported: bool) -> Self {
        Self {
            generation: 0,
            armed: None,
            status: ShutdownStatus {
                phase: if supported {
                    Phase::Disarmed
                } else {
                    Phase::Unavailable
                },
                mode: ShutdownMode::Recovery,
                dry_run: true,
                seconds_remaining: None,
                blockers: Vec::new(),
                attempts: 0,
                error: None,
                exhausted_turns: None,
                desktop_sessions: None,
                proxy_in_flight: None,
            },
            closing: false,
        }
    }

    #[cfg(test)]
    fn arm(&mut self, dry_run: bool, countdown_seconds: u64) -> Result<(), &'static str> {
        self.arm_with_mode(dry_run, countdown_seconds, ShutdownMode::Recovery)
    }

    fn arm_with_mode(
        &mut self,
        dry_run: bool,
        countdown_seconds: u64,
        mode: ShutdownMode,
    ) -> Result<(), &'static str> {
        if self.closing || self.status.phase == Phase::Unavailable {
            return Err("Codex Shutdown is unavailable");
        }
        if self.armed.is_some()
            || matches!(
                self.status.phase,
                Phase::Requesting | Phase::ShutdownRequested
            )
        {
            return Err("A Codex Shutdown run already exists");
        }
        if !matches!(countdown_seconds, 30 | 60 | 120) {
            return Err("Choose a 30, 60, or 120 second countdown");
        }
        self.generation = self.generation.wrapping_add(1);
        self.armed = Some(Armed {
            generation: self.generation,
            mode,
            countdown: Duration::from_secs(countdown_seconds),
            quiet: None,
            deadline: None,
        });
        self.status = ShutdownStatus {
            phase: Phase::Waiting,
            mode,
            dry_run,
            seconds_remaining: None,
            blockers: vec![Blocker::Checking],
            attempts: 0,
            error: None,
            exhausted_turns: None,
            desktop_sessions: None,
            proxy_in_flight: None,
        };
        Ok(())
    }

    fn status(&self, now: Instant) -> ShutdownStatus {
        let mut status = self.status.clone();
        status.seconds_remaining =
            self.armed
                .as_ref()
                .and_then(|armed| armed.deadline)
                .map(|deadline| {
                    // The countdown remains at zero while the final verification runs.
                    let remaining = deadline.saturating_duration_since(now);
                    remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)
                });
        status
    }

    fn finish(&mut self, phase: Phase, blockers: Vec<Blocker>) {
        self.armed = None;
        self.status.phase = phase;
        self.status.blockers = blockers;
        self.status.seconds_remaining = None;
    }

    fn cancel(&mut self) {
        if self.armed.is_some() {
            self.finish(Phase::Canceled, Vec::new());
        }
    }

    fn observe(&mut self, generation: u64, sample: Sample, now: Instant) -> Decision {
        let Some(armed) = self
            .armed
            .as_mut()
            .filter(|armed| armed.generation == generation)
        else {
            return Decision::Done;
        };
        let evidence = match sample {
            Ok(evidence) => {
                self.status.exhausted_turns = Some(evidence.exhausted_turns.len());
                self.status.desktop_sessions = Some(evidence.observed_threads);
                self.status.proxy_in_flight = Some(0);
                evidence
            }
            Err(blockers)
                if armed.deadline.is_some() || blockers.contains(&Blocker::ShutdownInProgress) =>
            {
                self.status.proxy_in_flight =
                    Some(usize::from(blockers.contains(&Blocker::ProxyBusy)));
                self.finish(Phase::Canceled, blockers);
                return Decision::Done;
            }
            Err(blockers) => {
                armed.quiet = None;
                self.status.exhausted_turns = None;
                self.status.desktop_sessions = None;
                self.status.proxy_in_flight =
                    Some(usize::from(blockers.contains(&Blocker::ProxyBusy)));
                self.status.blockers = blockers;
                self.status.attempts = 0;
                return Decision::Wait;
            }
        };
        if let Some(deadline) = armed.deadline {
            if armed
                .quiet
                .as_ref()
                .is_none_or(|quiet| quiet.evidence != evidence)
            {
                self.finish(Phase::Canceled, vec![Blocker::ActivityChanged]);
                return Decision::Done;
            }
            if now < deadline {
                return Decision::Wait;
            }
            if self.status.dry_run {
                self.finish(Phase::PreviewComplete, Vec::new());
                return Decision::Done;
            }
            return Decision::RequestShutdown;
        }

        self.status.attempts = evidence.attempts();
        if let Some(quiet) = armed
            .quiet
            .as_ref()
            .filter(|quiet| quiet.evidence == evidence)
        {
            if now.saturating_duration_since(quiet.since) >= QUIET_PERIOD {
                armed.deadline = Some(now + armed.countdown);
                self.status.phase = Phase::Countdown;
                self.status.blockers.clear();
            }
        } else {
            armed.quiet = Some(QuietPeriod {
                evidence,
                since: now,
            });
            self.status.blockers = vec![Blocker::Checking];
        }
        Decision::Wait
    }
}

/// Tracks work at request admission and through the end of its body. This
/// covers transport retries, capacity waits and stream reconnects regardless of
/// retry diagnostics. The generation also catches short requests between scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProxyActivity {
    generation: u64,
    in_flight: usize,
    dispatching_shutdown: bool,
}

static PROXY_ACTIVITY: Mutex<ProxyActivity> = Mutex::new(ProxyActivity {
    generation: 0,
    in_flight: 0,
    dispatching_shutdown: false,
});

pub(crate) struct ProxyWork(&'static Mutex<ProxyActivity>);

impl ProxyWork {
    pub(crate) fn begin() -> Result<Option<Self>, ProxyError> {
        if !cfg!(target_os = "windows") {
            return Ok(None);
        }
        Self::admit(&PROXY_ACTIVITY).map(Some)
    }

    fn admit(tracker: &'static Mutex<ProxyActivity>) -> Result<Self, ProxyError> {
        let mut activity = tracker.lock().map_err(|_| ProxyError::ShutdownInProgress)?;
        if activity.dispatching_shutdown {
            return Err(ProxyError::ShutdownInProgress);
        }
        activity.in_flight += 1;
        activity.generation = activity.generation.wrapping_add(1);
        Ok(Self(tracker))
    }
}

impl Drop for ProxyWork {
    fn drop(&mut self) {
        if let Ok(mut activity) = self.0.lock() {
            activity.in_flight -= 1;
        }
    }
}

struct ProxyShutdownHandoff<'a>(&'a Mutex<ProxyActivity>);

impl<'a> ProxyShutdownHandoff<'a> {
    fn acquire(tracker: &'a Mutex<ProxyActivity>, generation: u64) -> Result<Self, Blocker> {
        let mut activity = tracker.lock().map_err(|_| Blocker::ProxyBusy)?;
        if activity.in_flight != 0
            || activity.generation != generation
            || activity.dispatching_shutdown
        {
            return Err(Blocker::ProxyBusy);
        }
        activity.dispatching_shutdown = true;
        Ok(Self(tracker))
    }
}

impl Drop for ProxyShutdownHandoff<'_> {
    fn drop(&mut self) {
        if let Ok(mut activity) = self.0.lock() {
            activity.dispatching_shutdown = false;
        }
    }
}

fn proxy_activity() -> Result<ProxyActivity, Blocker> {
    PROXY_ACTIVITY
        .lock()
        .map(|value| *value)
        .map_err(|_| Blocker::ProxyBusy)
}

fn recovery_blockers(
    recovery: &ShutdownRecoveryEvidence,
    require_exhausted_recovery: bool,
) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    if recovery.pending {
        blockers.push(Blocker::RecoveryPending);
    }
    if recovery.uncertain {
        blockers.push(Blocker::RecoveryUncertain);
    }
    if recovery.not_exhausted {
        blockers.push(Blocker::RecoveryNotExhausted);
    }
    if require_exhausted_recovery && recovery.exhausted_turns.is_empty() && blockers.is_empty() {
        blockers.push(Blocker::NoExhaustedRecovery);
    }
    blockers
}

fn verify_exhausted_turns(
    failed_turns: &[(String, String)],
    exhausted_turns: &[(String, String, u32)],
    budget: u32,
) -> Result<(), Blocker> {
    if exhausted_turns
        .iter()
        .any(|(_, _, attempts)| *attempts != budget)
    {
        return Err(Blocker::RecoveryNotExhausted);
    }
    if failed_turns.is_empty()
        || failed_turns.len() != exhausted_turns.len()
        || !failed_turns.iter().all(|(thread, turn)| {
            exhausted_turns
                .iter()
                .any(|(exhausted_thread, exhausted_turn, _)| {
                    exhausted_thread == thread && exhausted_turn == turn
                })
        })
    {
        return Err(Blocker::RecoveryTurnMismatch);
    }
    Ok(())
}

fn sorted_exhausted_turns(recovery: &mut ShutdownRecoveryEvidence) {
    recovery.exhausted_turns.sort_unstable();
}

async fn sample_evidence(app: &AppState, mode: ShutdownMode) -> Sample {
    sample_evidence_with_handoff(app, mode, None).await
}

async fn sample_evidence_with_handoff(
    app: &AppState,
    mode: ShutdownMode,
    handoff: Option<&mut crate::codex_desktop::CodexShutdownDesktopHandoff>,
) -> Sample {
    if session_is_ending() {
        return Err(vec![Blocker::ShutdownInProgress]);
    }
    if app.codex_startup_reconciliation_pending() {
        return Err(vec![Blocker::Checking]);
    }
    let activity = proxy_activity().map_err(|blocker| vec![blocker])?;
    if activity.in_flight != 0 {
        return Err(vec![Blocker::ProxyBusy]);
    }
    let proxy_status = app
        .proxy_service
        .get_status()
        .await
        .map_err(|_| vec![Blocker::ProxyBusy])?;
    if proxy_status.active_connections != 0 {
        return Err(vec![Blocker::ProxyBusy]);
    }
    let policy = RetryPolicy::read(app)
        .await
        .ok_or_else(|| vec![Blocker::RecoveryUncertain])?;
    let mut recovery = shutdown_recovery_evidence();
    let require_exhausted_recovery = mode == ShutdownMode::Recovery;
    let mut blockers = recovery_blockers(&recovery, require_exhausted_recovery);
    if require_exhausted_recovery && !policy.has_bounded_recovery() {
        blockers.push(Blocker::RetryConfiguration);
    }
    if !blockers.is_empty() {
        return Err(blockers);
    }
    sorted_exhausted_turns(&mut recovery);
    let references: Vec<_> = recovery
        .exhausted_turns
        .iter()
        .map(|(thread, _, _)| thread.clone())
        .collect();
    let desktop = crate::codex_desktop::codex_shutdown_desktop_activity(&references, handoff)
        .await
        .ok_or_else(|| vec![Blocker::SessionCoverage])?;
    if !desktop.complete {
        blockers.push(Blocker::SessionCoverage);
    }
    if desktop.active {
        blockers.push(Blocker::RunningSessions);
    }
    if !blockers.is_empty() {
        return Err(blockers);
    }
    if mode == ShutdownMode::Recovery {
        verify_exhausted_turns(
            &desktop.failed_turns,
            &recovery.exhausted_turns,
            policy.continuation_budget,
        )
        .map_err(|blocker| vec![blocker])?;
    } else {
        if desktop.observed_threads == 0 {
            return Err(vec![Blocker::NoObservedSessions]);
        }
        if desktop.active || desktop.pending_work {
            return Err(vec![Blocker::RunningSessions]);
        }
        if !desktop.all_threads_terminal || desktop.terminal_failures != 0 {
            return Err(vec![Blocker::SessionCoverage]);
        }
    }
    let desktops = desktop.verified_desktops.clone();
    let process_check = tauri::async_runtime::spawn_blocking(move || check_processes(&desktops))
        .await
        .map_err(|_| vec![Blocker::WindowsSessionUnknown])?;
    process_check.map_err(|blocker| vec![blocker])?;
    let mut after = shutdown_recovery_evidence();
    let after_blockers = recovery_blockers(&after, require_exhausted_recovery);
    if !after_blockers.is_empty() {
        return Err(after_blockers);
    }
    sorted_exhausted_turns(&mut after);
    if after.exhausted_turns != recovery.exhausted_turns
        || proxy_activity().map_err(|blocker| vec![blocker])? != activity
        || RetryPolicy::read(app).await.as_ref() != Some(&policy)
    {
        return Err(vec![Blocker::ActivityChanged]);
    }
    if session_is_ending() {
        return Err(vec![Blocker::ShutdownInProgress]);
    }
    Ok(Evidence {
        mode,
        revision: desktop.revision,
        exhausted_turns: recovery.exhausted_turns,
        observed_threads: desktop.observed_threads,
        all_threads_terminal: desktop.all_threads_terminal,
        pending_work: desktop.pending_work,
        terminal_failures: desktop.terminal_failures,
        desktops: desktop.verified_desktops,
        proxy_generation: activity.generation,
        policy,
    })
}

#[derive(Clone)]
pub(crate) struct ShutdownCoordinator {
    state: Arc<Mutex<CoordinatorState>>,
    wake: Arc<Notify>,
}

impl ShutdownCoordinator {
    pub(crate) fn start(app: AppState) -> Self {
        let supported = cfg!(target_os = "windows");
        let coordinator = Self {
            state: Arc::new(Mutex::new(CoordinatorState::new(supported))),
            wake: Arc::new(Notify::new()),
        };
        if supported {
            let running = coordinator.clone();
            tauri::async_runtime::spawn(async move { running.run(app).await });
        }
        coordinator
    }

    pub(crate) fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closing = true;
            state.cancel();
        }
        self.wake.notify_one();
    }

    async fn run(&self, app: AppState) {
        loop {
            let armed = match self.state.lock() {
                Ok(state) if !state.closing => state
                    .armed
                    .as_ref()
                    .map(|armed| (armed.generation, armed.mode)),
                _ => return,
            };
            let Some((generation, mode)) = armed else {
                self.wake.notified().await;
                continue;
            };
            let sample = tokio::time::timeout(SAMPLE_TIMEOUT, sample_evidence(&app, mode))
                .await
                .unwrap_or_else(|_| Err(vec![Blocker::SessionCoverage]));
            let decision = match self.state.lock() {
                Ok(mut state) => state.observe(generation, sample, Instant::now()),
                Err(_) => return,
            };
            match decision {
                Decision::RequestShutdown => self.dispatch(generation, &app).await,
                Decision::Done => continue,
                Decision::Wait => {}
            }
            let due = self.state.lock().ok().and_then(|state| {
                state
                    .armed
                    .as_ref()
                    .filter(|armed| armed.generation == generation)
                    .map(|armed| armed.deadline)
            });
            if let Some(deadline) = due {
                let delay = deadline.map_or(SAMPLE_INTERVAL, |deadline| {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(SAMPLE_INTERVAL)
                });
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }

    async fn dispatch(&self, generation: u64, app: &AppState) {
        let sample_started = Instant::now();
        let mode = match self.state.lock() {
            Ok(state) => state
                .armed
                .as_ref()
                .filter(|armed| armed.generation == generation)
                .map(|armed| armed.mode),
            Err(_) => return,
        };
        let Some(mode) = mode else { return };
        let mut renderer_handoff = crate::codex_desktop::CodexShutdownDesktopHandoff::new();
        let final_sample = tokio::time::timeout(
            SAMPLE_TIMEOUT,
            sample_evidence_with_handoff(app, mode, Some(&mut renderer_handoff)),
        )
        .await
        .unwrap_or_else(|_| Err(vec![Blocker::SessionCoverage]));
        let final_valid = match final_sample {
            Ok(evidence) => match self.state.lock() {
                Ok(state) => state
                    .armed
                    .as_ref()
                    .filter(|armed| armed.generation == generation)
                    .and_then(|armed| armed.quiet.as_ref())
                    .is_some_and(|quiet| quiet.evidence == evidence),
                Err(_) => return,
            },
            Err(blockers) => {
                if let Ok(mut state) = self.state.lock() {
                    if state
                        .armed
                        .as_ref()
                        .is_some_and(|armed| armed.generation == generation)
                    {
                        state.finish(Phase::Canceled, blockers);
                    }
                }
                false
            }
        };
        if !final_valid {
            if let Ok(mut state) = self.state.lock() {
                if state
                    .armed
                    .as_ref()
                    .is_some_and(|armed| armed.generation == generation)
                {
                    state.finish(Phase::Canceled, vec![Blocker::ActivityChanged]);
                }
            }
            return;
        }
        let coordinator = self.clone();
        let app = app.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            coordinator.dispatch_inner(generation, &app, sample_started, &renderer_handoff);
        })
        .await;
        if result.is_err() {
            if let Ok(mut state) = self.state.lock() {
                if state.generation == generation
                    && (state.armed.is_some() || state.status.phase == Phase::Requesting)
                {
                    state.finish(Phase::Failed, Vec::new());
                    state.status.error =
                        Some("Could not verify the Windows shutdown request".into());
                }
            }
        } else {
            self.monitor_shutdown_request(generation).await;
        }
    }

    async fn monitor_shutdown_request(&self, generation: u64) {
        // InitiateShutdownW has a zero-second grace period. Allow Windows time
        // to begin session end, then retain ownership while that session ends.
        // A blocked or canceled shutdown must leave this one-shot armable again.
        let mut monitor = ShutdownRequestMonitor::new(generation, Instant::now());
        loop {
            let session_is_ending = session_is_ending();
            let keep_monitoring = match self.state.lock() {
                Ok(mut state) => monitor.observe(&mut state, session_is_ending, Instant::now()),
                Err(_) => false,
            };
            if !keep_monitoring {
                return;
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(SHUTDOWN_OBSERVATION_INTERVAL) => {}
            }
        }
    }

    fn dispatch_inner(
        &self,
        generation: u64,
        app: &AppState,
        sample_started: Instant,
        renderer_handoff: &crate::codex_desktop::CodexShutdownDesktopHandoff,
    ) {
        let (mode, desktops, proxy_generation, exhausted_turns, policy) = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            let Some(evidence) = state
                .armed
                .as_ref()
                .filter(|armed| armed.generation == generation)
                .and_then(|armed| armed.quiet.as_ref())
                .map(|quiet| &quiet.evidence)
            else {
                return;
            };
            (
                evidence.mode,
                evidence.desktops.clone(),
                evidence.proxy_generation,
                evidence.exhausted_turns.clone(),
                evidence.policy.clone(),
            )
        };
        let invalidated = if session_is_ending() {
            Some(Blocker::ShutdownInProgress)
        } else if let Err(blocker) = check_processes(&desktops) {
            Some(blocker)
        } else {
            match tauri::async_runtime::block_on(RetryPolicy::read(app)) {
                None => Some(Blocker::RecoveryUncertain),
                Some(current) if current != policy => Some(Blocker::ActivityChanged),
                Some(_) => {
                    let mut recovery = shutdown_recovery_evidence();
                    sorted_exhausted_turns(&mut recovery);
                    recovery_blockers(&recovery, mode == ShutdownMode::Recovery)
                        .first()
                        .copied()
                        .or_else(|| {
                            (recovery.exhausted_turns != exhausted_turns)
                                .then_some(Blocker::ActivityChanged)
                        })
                }
            }
        };
        let handoff = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state
                .armed
                .as_ref()
                .is_none_or(|armed| armed.generation != generation)
            {
                return;
            }
            if let Some(blocker) = invalidated {
                state.finish(Phase::Canceled, vec![blocker]);
                return;
            }
            if sample_started.elapsed() >= SAMPLE_TIMEOUT {
                state.finish(Phase::Canceled, vec![Blocker::SessionCoverage]);
                return;
            }
            // Reserve admission in a short critical section. The Windows call
            // and the evidence checks can both block on other processes.
            let handoff = match ProxyShutdownHandoff::acquire(&PROXY_ACTIVITY, proxy_generation) {
                Ok(handoff) => handoff,
                Err(blocker) => {
                    state.finish(Phase::Canceled, vec![blocker]);
                    return;
                }
            };
            state.finish(Phase::Requesting, Vec::new());
            handoff
        };
        if !renderer_handoff.confirm() {
            drop(handoff);
            if let Ok(mut state) = self.state.lock() {
                if state.generation == generation && state.status.phase == Phase::Requesting {
                    state.finish(Phase::Canceled, vec![Blocker::ActivityChanged]);
                }
            }
            return;
        }
        log::info!("Codex Shutdown dispatching a full Windows power off");
        let dispatch_started = Instant::now();
        let outcome = request_shutdown();
        drop(handoff);
        let elapsed_ms = dispatch_started.elapsed().as_millis();
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        match outcome {
            OsOutcome::Requested => {
                log::info!("Codex Shutdown requested Windows power off ({elapsed_ms} ms)");
                state.finish(Phase::ShutdownRequested, Vec::new());
            }
            OsOutcome::AlreadyScheduled => {
                log::info!("Codex Shutdown found an existing Windows shutdown ({elapsed_ms} ms)");
                state.finish(Phase::Canceled, vec![Blocker::ShutdownInProgress]);
            }
            OsOutcome::Failed(code) => {
                log::warn!("Codex Shutdown failed with Windows error {code} ({elapsed_ms} ms)");
                state.finish(Phase::Failed, Vec::new());
                state.status.error = Some(format!(
                    "Windows rejected the shutdown request (error {code})."
                ));
            }
        }
    }
}

fn check_processes(desktops: &[ProcessIdentity]) -> Result<(), Blocker> {
    #[cfg(target_os = "windows")]
    {
        match windows::check_codex_processes(desktops) {
            Ok(false) => Ok(()),
            Ok(true) => Err(Blocker::ExternalCodex),
            Err(_) => Err(Blocker::WindowsSessionUnknown),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (desktops, Blocker::ExternalCodex);
        Err(Blocker::WindowsSessionUnknown)
    }
}

pub(crate) fn session_is_ending() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::windows_session_is_shutting_down()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

enum OsOutcome {
    Requested,
    AlreadyScheduled,
    Failed(u32),
}

fn request_shutdown() -> OsOutcome {
    if session_is_ending() {
        return OsOutcome::AlreadyScheduled;
    }
    #[cfg(target_os = "windows")]
    {
        match windows::request_shutdown() {
            Ok(()) => OsOutcome::Requested,
            Err(windows::RequestError::AlreadyScheduled) => OsOutcome::AlreadyScheduled,
            Err(windows::RequestError::Windows(code)) => OsOutcome::Failed(code),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = OsOutcome::Requested;
        OsOutcome::Failed(50) // ERROR_NOT_SUPPORTED
    }
}

#[tauri::command]
pub(crate) fn get_codex_shutdown_status(
    coordinator: tauri::State<'_, ShutdownCoordinator>,
) -> Result<ShutdownStatus, String> {
    coordinator
        .state
        .lock()
        .map(|state| state.status(Instant::now()))
        .map_err(|_| "Codex Shutdown state is unavailable".into())
}

#[tauri::command]
pub(crate) fn arm_codex_shutdown(
    coordinator: tauri::State<'_, ShutdownCoordinator>,
    dry_run: bool,
    countdown_seconds: u64,
    mode: Option<ShutdownMode>,
) -> Result<ShutdownStatus, String> {
    let mut state = coordinator
        .state
        .lock()
        .map_err(|_| "Codex Shutdown state is unavailable")?;
    state.arm_with_mode(
        dry_run,
        countdown_seconds,
        mode.unwrap_or(ShutdownMode::Recovery),
    )?;
    let status = state.status(Instant::now());
    drop(state);
    coordinator.wake.notify_one();
    Ok(status)
}

#[tauri::command]
pub(crate) fn cancel_codex_shutdown(
    coordinator: tauri::State<'_, ShutdownCoordinator>,
) -> Result<ShutdownStatus, String> {
    let mut state = coordinator
        .state
        .lock()
        .map_err(|_| "Codex Shutdown state is unavailable")?;
    state.cancel();
    let status = state.status(Instant::now());
    drop(state);
    coordinator.wake.notify_one();
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RetryPolicy {
        RetryPolicy {
            mode: StreamRetryMode::Aggressive,
            continuation_budget: 3,
            unlimited_reconnects: false,
            capacity_retry: true,
            capacity_max_wait: None,
            failover: false,
            max_retries: 0,
            provider_revision: None,
        }
    }

    fn evidence(revision: &str) -> Evidence {
        Evidence {
            mode: ShutdownMode::Recovery,
            revision: revision.to_string(),
            exhausted_turns: vec![("thread".to_string(), "turn".to_string(), 3)],
            observed_threads: 1,
            all_threads_terminal: false,
            pending_work: false,
            terminal_failures: 0,
            desktops: Vec::new(),
            proxy_generation: 1,
            policy: policy(),
        }
    }

    #[test]
    fn arm_requires_a_supported_countdown_and_starts_waiting() {
        let mut state = CoordinatorState::new(true);
        assert!(state.arm(true, 45).is_err());
        state.arm(true, 30).expect("supported countdown");
        assert_eq!(state.status.phase, Phase::Waiting);
        assert_eq!(state.status.dry_run, true);
        assert_eq!(state.status.blockers, vec![Blocker::Checking]);
    }

    fn requested_shutdown() -> CoordinatorState {
        let mut state = CoordinatorState::new(true);
        state.arm(false, 30).expect("supported countdown");
        state.finish(Phase::ShutdownRequested, Vec::new());
        state
    }

    #[test]
    fn accepted_shutdown_that_never_starts_becomes_armable_after_the_bound() {
        let started = Instant::now();
        let mut state = requested_shutdown();
        let mut monitor = ShutdownRequestMonitor::new(state.generation, started);
        assert!(monitor.observe(
            &mut state,
            false,
            started + SHUTDOWN_OBSERVATION_TIMEOUT - Duration::from_nanos(1),
        ));
        assert_eq!(state.status.phase, Phase::ShutdownRequested);
        assert!(state.arm(false, 30).is_err());
        assert!(!monitor.observe(&mut state, false, started + SHUTDOWN_OBSERVATION_TIMEOUT,));
        assert_eq!(state.status.phase, Phase::Canceled);
        assert_eq!(state.status.blockers, vec![Blocker::ShutdownAbandoned]);
        state
            .arm(false, 30)
            .expect("abandoned request can be rearmed");
    }

    #[test]
    fn accepted_shutdown_becomes_armable_when_observed_session_end_is_abandoned() {
        let started = Instant::now();
        let mut state = requested_shutdown();
        let mut monitor = ShutdownRequestMonitor::new(state.generation, started);
        assert!(monitor.observe(&mut state, true, started));
        assert!(!monitor.observe(&mut state, false, started + Duration::from_secs(1)));
        assert_eq!(state.status.phase, Phase::Canceled);
        assert_eq!(state.status.blockers, vec![Blocker::ShutdownAbandoned]);
        state
            .arm(false, 30)
            .expect("abandoned request can be rearmed");
    }

    #[test]
    fn genuine_session_end_keeps_the_accepted_shutdown_owned_until_exit() {
        let started = Instant::now();
        let mut state = requested_shutdown();
        let mut monitor = ShutdownRequestMonitor::new(state.generation, started);
        for elapsed in [Duration::ZERO, SHUTDOWN_OBSERVATION_TIMEOUT * 2] {
            assert!(monitor.observe(&mut state, true, started + elapsed));
            assert_eq!(state.status.phase, Phase::ShutdownRequested);
            assert!(state.arm(false, 30).is_err());
        }
        state.closing = true;
        assert!(!monitor.observe(&mut state, true, started));
        assert_eq!(state.status.phase, Phase::ShutdownRequested);
    }

    #[test]
    fn shutdown_monitor_preserves_a_canceled_or_rearmed_generation() {
        let started = Instant::now();
        let mut state = requested_shutdown();
        let mut monitor = ShutdownRequestMonitor::new(state.generation, started);
        state.finish(Phase::Canceled, vec![Blocker::ActivityChanged]);
        assert!(!monitor.observe(&mut state, false, started + SHUTDOWN_OBSERVATION_TIMEOUT));
        assert_eq!(state.status.blockers, vec![Blocker::ActivityChanged]);

        state.arm(false, 30).expect("next run");
        let rearmed_generation = state.generation;
        assert!(!monitor.observe(&mut state, false, started + SHUTDOWN_OBSERVATION_TIMEOUT));
        assert_eq!(state.generation, rearmed_generation);
        assert_eq!(state.status.phase, Phase::Waiting);
        assert_eq!(state.status.blockers, vec![Blocker::Checking]);

        state.finish(Phase::ShutdownRequested, Vec::new());
        assert!(!monitor.observe(&mut state, false, started + SHUTDOWN_OBSERVATION_TIMEOUT));
        assert_eq!(state.generation, rearmed_generation);
        assert_eq!(state.status.phase, Phase::ShutdownRequested);
        assert!(state.status.blockers.is_empty());
    }

    #[test]
    fn evidence_revision_is_part_of_stability() {
        let first = evidence("renderer-1");
        let mut second = evidence("renderer-1");
        assert_eq!(first, second);
        second.revision = "renderer-2".into();
        assert_ne!(first, second);
    }

    #[test]
    fn stable_evidence_enters_countdown_and_changed_evidence_cancels() {
        let mut state = CoordinatorState::new(true);
        state.arm(false, 30).expect("supported countdown");
        let started = Instant::now();
        assert_eq!(
            state.observe(1, Ok(evidence("stable")), started),
            Decision::Wait
        );
        assert_eq!(
            state.observe(1, Ok(evidence("stable")), started + QUIET_PERIOD,),
            Decision::Wait
        );
        assert_eq!(state.status.phase, Phase::Countdown);
        assert_eq!(
            state.observe(
                1,
                Ok(evidence("changed")),
                started + QUIET_PERIOD + Duration::from_secs(1),
            ),
            Decision::Done
        );
        assert_eq!(state.status.phase, Phase::Canceled);
        assert_eq!(state.status.blockers, vec![Blocker::ActivityChanged]);
    }

    #[test]
    fn live_countdown_requires_a_clear_sample_at_expiry() {
        let started = Instant::now();
        let expiry = started + QUIET_PERIOD + Duration::from_secs(30);
        for blocker in [
            Blocker::RunningSessions,
            Blocker::ExternalCodex,
            Blocker::ProxyBusy,
            Blocker::RecoveryPending,
            Blocker::RecoveryUncertain,
            Blocker::RecoveryNotExhausted,
            Blocker::RecoveryTurnMismatch,
            Blocker::NoExhaustedRecovery,
            Blocker::RetryConfiguration,
            Blocker::SessionCoverage,
            Blocker::WindowsSessionUnknown,
            Blocker::ShutdownInProgress,
        ] {
            let mut state = CoordinatorState::new(true);
            state.arm(false, 30).expect("supported countdown");
            state.observe(1, Ok(evidence("stable")), started);
            state.observe(1, Ok(evidence("stable")), started + QUIET_PERIOD);
            assert_eq!(state.status.phase, Phase::Countdown);
            assert_eq!(state.observe(1, Err(vec![blocker]), expiry), Decision::Done);
            assert_eq!(state.status.phase, Phase::Canceled);
            assert_eq!(state.status.blockers, vec![blocker]);
        }

        let mut state = CoordinatorState::new(true);
        state.arm(false, 30).expect("supported countdown");
        state.observe(1, Ok(evidence("stable")), started);
        state.observe(1, Ok(evidence("stable")), started + QUIET_PERIOD);
        assert_eq!(
            state.observe(1, Ok(evidence("stable")), expiry),
            Decision::RequestShutdown
        );
    }

    #[test]
    fn proxy_handoff_excludes_work_without_holding_the_activity_lock() {
        static TRACKER: Mutex<ProxyActivity> = Mutex::new(ProxyActivity {
            generation: 0,
            in_flight: 0,
            dispatching_shutdown: false,
        });

        let work = ProxyWork::admit(&TRACKER).expect("proxy admission");
        assert!(matches!(
            ProxyShutdownHandoff::acquire(&TRACKER, 1),
            Err(Blocker::ProxyBusy)
        ));
        drop(work);
        assert!(matches!(
            ProxyShutdownHandoff::acquire(&TRACKER, 0),
            Err(Blocker::ProxyBusy)
        ));

        let handoff = ProxyShutdownHandoff::acquire(&TRACKER, 1).expect("handoff reserved");
        assert!(TRACKER.try_lock().is_ok());
        assert!(matches!(
            ProxyWork::admit(&TRACKER),
            Err(ProxyError::ShutdownInProgress)
        ));
        drop(handoff);
        assert!(ProxyWork::admit(&TRACKER).is_ok());
    }

    #[test]
    fn recovery_turns_must_match_the_observed_head_and_current_budget() {
        let exact = [("thread".into(), "turn".into())];
        let exhausted = evidence("stable").exhausted_turns;
        assert_eq!(verify_exhausted_turns(&exact, &exhausted, 3), Ok(()));
        assert_eq!(
            verify_exhausted_turns(&exact, &exhausted, 2),
            Err(Blocker::RecoveryNotExhausted)
        );
        for current in [
            vec![],
            vec![("thread".into(), "later".into())],
            vec![
                ("thread".into(), "turn".into()),
                ("unknown".into(), "old".into()),
            ],
        ] {
            assert_eq!(
                verify_exhausted_turns(&current, &exhausted, 3),
                Err(Blocker::RecoveryTurnMismatch)
            );
        }
    }

    #[test]
    fn dry_run_finishes_after_countdown_without_os_dispatch() {
        let mut state = CoordinatorState::new(true);
        state.arm(true, 30).expect("supported countdown");
        let started = Instant::now();
        state.observe(1, Ok(evidence("stable")), started);
        state.observe(1, Ok(evidence("stable")), started + QUIET_PERIOD);
        assert_eq!(
            state.observe(
                1,
                Ok(evidence("stable")),
                started + QUIET_PERIOD + Duration::from_secs(31),
            ),
            Decision::Done
        );
        assert_eq!(state.status.phase, Phase::PreviewComplete);
    }

    #[test]
    fn blockers_reset_the_quiet_period() {
        let mut state = CoordinatorState::new(true);
        state.arm(true, 30).expect("supported countdown");
        let started = Instant::now();
        state.observe(1, Ok(evidence("stable")), started);
        assert_eq!(
            state.observe(
                1,
                Err(vec![Blocker::RunningSessions]),
                started + Duration::from_secs(1),
            ),
            Decision::Wait
        );
        assert_eq!(state.status.phase, Phase::Waiting);
        state.observe(
            1,
            Ok(evidence("stable")),
            started + QUIET_PERIOD + Duration::from_secs(1),
        );
        assert_eq!(state.status.phase, Phase::Waiting);
    }

    #[test]
    fn recovery_blockers_require_exhausted_recovery_evidence() {
        let empty = ShutdownRecoveryEvidence::default();
        assert_eq!(
            recovery_blockers(&empty, true),
            vec![Blocker::NoExhaustedRecovery]
        );
        assert!(recovery_blockers(&empty, false).is_empty());

        let exhausted = ShutdownRecoveryEvidence {
            exhausted_turns: vec![("thread".into(), "turn".into(), 3)],
            ..Default::default()
        };
        assert!(recovery_blockers(&exhausted, true).is_empty());
    }
}
