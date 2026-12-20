//! Bounded observations from the existing request trace owner. Payloads and
//! history identities never enter this store.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

const MAX_RUNTIME_TRACES: usize = 512;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HistoryScopeObservation {
    OwnThread,
    Legacy,
    MissingOrAmbiguous,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestRuntimeTelemetry {
    pub trace_id: String,
    pub observed_at_ms: i64,
    pub is_subagent: Option<bool>,
    pub upstream_attempts: Option<u64>,
    pub replay_bytes: Option<u64>,
    pub upstream_successes: Option<u64>,
    pub upstream_responses: Option<u64>,
    pub upstream_429s: Option<u64>,
    pub capacity_events: Option<u64>,
    pub queue_wait_ms: Option<u64>,
    pub admission_acquisitions: Option<u64>,
    pub admission_reacquisitions: Option<u64>,
    pub history_scope: Option<HistoryScopeObservation>,
    pub history_restored_items: Option<u64>,
    pub history_enriched_items: Option<u64>,
    pub exact_duplicates_dropped: Option<u64>,
    pub task_forwarded: Option<bool>,
    #[serde(skip)]
    pub(super) task_prepared: bool,
}

struct RuntimeStore {
    traces: VecDeque<RequestRuntimeTelemetry>,
    started_at_ms: i64,
    sample_capped: bool,
}

impl Default for RuntimeStore {
    fn default() -> Self {
        Self {
            traces: VecDeque::new(),
            started_at_ms: chrono::Utc::now().timestamp_millis(),
            sample_capped: false,
        }
    }
}

impl RuntimeStore {
    fn observe(
        &mut self,
        trace: &str,
        create: bool,
        update: impl FnOnce(&mut RequestRuntimeTelemetry),
    ) {
        // Production traces are UUIDs. Reject unbounded or content-bearing keys.
        if trace.is_empty()
            || trace.len() > 64
            || !trace
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            return;
        }
        let index = self
            .traces
            .iter()
            .position(|record| record.trace_id == trace);
        let record = match index {
            Some(index) => self.traces.get_mut(index).expect("existing trace"),
            None => {
                if !create {
                    return;
                }
                if self.traces.len() == MAX_RUNTIME_TRACES {
                    self.traces.pop_front();
                    self.sample_capped = true;
                }
                self.traces.push_back(RequestRuntimeTelemetry {
                    trace_id: trace.to_owned(),
                    ..Default::default()
                });
                self.traces.back_mut().expect("inserted trace")
            }
        };
        record.observed_at_ms = chrono::Utc::now().timestamp_millis();
        update(record);
    }
}

fn store() -> &'static Mutex<RuntimeStore> {
    static STORE: OnceLock<Mutex<RuntimeStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(RuntimeStore::default()))
}

fn observe(trace: &str, update: impl FnOnce(&mut RequestRuntimeTelemetry)) {
    if !crate::settings::current_request_health_diagnostics_active() {
        return;
    }
    store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .observe(trace, true, update);
}

fn observe_existing(trace: &str, update: impl FnOnce(&mut RequestRuntimeTelemetry)) {
    if !crate::settings::current_request_health_diagnostics_active() {
        return;
    }
    store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .observe(trace, false, update);
}

fn add(counter: &mut Option<u64>, value: u64) {
    *counter = Some(counter.unwrap_or_default().saturating_add(value));
}

#[derive(Debug, Clone)]
pub(crate) struct RequestRuntimeSnapshot {
    pub started_at_ms: i64,
    pub captured_at_ms: i64,
    pub retained_requests: usize,
    pub limit: usize,
    pub sample_capped: bool,
    pub diagnostics_enabled: bool,
    pub requests: Vec<RequestRuntimeTelemetry>,
}

pub(crate) fn snapshot() -> RequestRuntimeSnapshot {
    let store = store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let enabled = crate::settings::current_request_health_diagnostics_active();
    let requests = if enabled {
        store.traces.iter().cloned().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    RequestRuntimeSnapshot {
        started_at_ms: store.started_at_ms,
        captured_at_ms: chrono::Utc::now().timestamp_millis(),
        retained_requests: requests.len(),
        limit: MAX_RUNTIME_TRACES,
        sample_capped: store.sample_capped,
        diagnostics_enabled: enabled,
        requests,
    }
}

pub(crate) fn role(trace: &str, is_subagent: bool) {
    observe(trace, |record| record.is_subagent = Some(is_subagent));
}

pub(crate) fn scope(trace: &str, scope: Option<&str>) {
    observe_existing(trace, |record| {
        record.history_scope = Some(match scope {
            Some("legacy") => HistoryScopeObservation::Legacy,
            Some(_) => HistoryScopeObservation::OwnThread,
            None => HistoryScopeObservation::MissingOrAmbiguous,
        });
    });
}

pub(crate) fn dispatched(trace: &str, bytes: usize) {
    observe_existing(trace, |record| {
        let replay = record.upstream_attempts.unwrap_or_default() > 0;
        add(&mut record.upstream_attempts, 1);
        add(
            &mut record.replay_bytes,
            if replay { bytes as u64 } else { 0 },
        );
        record.upstream_successes.get_or_insert(0);
        record.upstream_429s.get_or_insert(0);
        if record.task_prepared {
            record.task_forwarded = Some(true);
        }
    });
}

pub(crate) fn upstream_status(trace: &str, status: u16) {
    observe_existing(trace, |record| {
        add(&mut record.upstream_responses, 1);
        add(
            &mut record.upstream_successes,
            u64::from((200..300).contains(&status)),
        );
        add(&mut record.upstream_429s, u64::from(status == 429));
    });
}

pub(crate) fn capacity(trace: &str) {
    observe_existing(trace, |record| add(&mut record.capacity_events, 1));
}

pub(crate) fn admission(trace: &str, wait_ms: u64, reacquisition: bool, acquired: bool) {
    observe_existing(trace, |record| {
        add(&mut record.queue_wait_ms, wait_ms);
        if acquired {
            add(&mut record.admission_acquisitions, 1);
            add(
                &mut record.admission_reacquisitions,
                u64::from(reacquisition),
            );
        }
    });
}

pub(crate) fn history(trace: &str, restored: usize, enriched: usize) {
    observe_existing(trace, |record| {
        add(&mut record.history_restored_items, restored as u64);
        add(&mut record.history_enriched_items, enriched as u64);
    });
}

pub(crate) fn agent_projection(trace: &str, duplicates: usize, forwarded: usize) {
    observe_existing(trace, |record| {
        add(&mut record.exact_duplicates_dropped, duplicates as u64);
        record.task_prepared |= forwarded > 0;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_store_is_bounded_and_coverage_stays_unknown_until_observed() {
        let mut store = RuntimeStore::default();
        for index in 0..MAX_RUNTIME_TRACES * 4 {
            store.observe(&format!("{index:x}"), true, |record| {
                record.upstream_attempts = Some(1)
            });
        }
        assert_eq!(store.traces.len(), MAX_RUNTIME_TRACES);
        assert!(store.sample_capped);
        let record = store.traces.back().unwrap();
        assert_eq!(record.upstream_attempts, Some(1));
        assert_eq!(record.queue_wait_ms, None);
        assert_eq!(record.history_restored_items, None);
        assert_eq!(record.exact_duplicates_dropped, None);
        assert_eq!(record.task_forwarded, None);
        let before = store.traces.len();
        store.observe("private prompt content", true, |_| panic!("rejected key"));
        assert_eq!(store.traces.len(), before);
    }

    #[test]
    fn post_eviction_events_do_not_create_phantom_traces() {
        let mut store = RuntimeStore::default();
        store.observe("a001", true, |record| record.is_subagent = Some(true));
        for index in 0..=MAX_RUNTIME_TRACES {
            store.observe(&format!("{index:x}-a"), true, |_| {});
        }
        let retained = store.traces.len();
        store.observe("a001", false, |record| record.upstream_attempts = Some(99));
        assert_eq!(store.traces.len(), retained);
        assert!(!store.traces.iter().any(|record| record.trace_id == "a001"));
    }

    #[test]
    fn task_forwarded_is_set_only_when_prepared_task_is_dispatched() {
        let mut store = RuntimeStore::default();
        store.observe("d1", true, |_| {});
        store.observe("d1", false, |record| {
            record.task_prepared = true;
            record.exact_duplicates_dropped = Some(0);
        });
        store.observe("d1", false, |record| {
            let replay = record.upstream_attempts.unwrap_or_default() > 0;
            add(&mut record.upstream_attempts, 1);
            add(&mut record.replay_bytes, if replay { 12 } else { 0 });
            record.task_forwarded = Some(true);
        });
        assert_eq!(store.traces.back().unwrap().task_forwarded, Some(true));

        store.observe("d2", true, |_| {});
        store.observe("d2", false, |record| record.task_prepared = true);
        assert_eq!(store.traces.back().unwrap().task_forwarded, None);
    }

    #[test]
    fn zero_history_and_projection_observations_are_retained() {
        let mut store = RuntimeStore::default();
        store.observe("e1", true, |_| {});
        store.observe("e1", false, |record| {
            add(&mut record.history_restored_items, 0);
            add(&mut record.history_enriched_items, 0);
            add(&mut record.exact_duplicates_dropped, 0);
        });
        let record = store.traces.back().unwrap();
        assert_eq!(record.history_restored_items, Some(0));
        assert_eq!(record.history_enriched_items, Some(0));
        assert_eq!(record.exact_duplicates_dropped, Some(0));
    }

    #[test]
    fn counters_saturate_without_wrapping() {
        let mut counter = Some(u64::MAX);
        add(&mut counter, 1);
        assert_eq!(counter, Some(u64::MAX));
    }
}
