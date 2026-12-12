use chrono::{DateTime, Utc};
use serde::Serialize;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestRetrySnapshot {
    pub stream_scheduled: u64,
    pub stream_dispatched: u64,
    pub stream_exhausted: u64,
    pub transport_retries: u64,
    pub latest_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy)]
pub(crate) enum RetryEvent {
    StreamScheduled,
    StreamDispatched,
    StreamExhausted,
    TransportRetry,
}

static RETRIES: Mutex<RequestRetrySnapshot> = Mutex::new(RequestRetrySnapshot {
    stream_scheduled: 0,
    stream_dispatched: 0,
    stream_exhausted: 0,
    transport_retries: 0,
    latest_at: None,
});

impl RequestRetrySnapshot {
    fn record(&mut self, event: RetryEvent, now: DateTime<Utc>) {
        let count = match event {
            RetryEvent::StreamScheduled => &mut self.stream_scheduled,
            RetryEvent::StreamDispatched => &mut self.stream_dispatched,
            RetryEvent::StreamExhausted => &mut self.stream_exhausted,
            RetryEvent::TransportRetry => &mut self.transport_retries,
        };
        *count = count.saturating_add(1);
        self.latest_at = Some(now);
    }
}

pub(crate) fn record(event: RetryEvent) {
    #[cfg(test)]
    if TEST_RETRIES.with(|retries| {
        let mut retries = retries.borrow_mut();
        let Some((enabled, counters)) = retries.as_mut() else {
            return false;
        };
        if *enabled {
            counters.record(event, Utc::now());
        }
        true
    }) {
        return;
    }

    if crate::settings::current_request_health_diagnostics_active() {
        RETRIES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(event, Utc::now());
    }
}

pub(crate) fn snapshot() -> RequestRetrySnapshot {
    #[cfg(test)]
    if let Some((_, counters)) = TEST_RETRIES.with(|retries| *retries.borrow()) {
        return counters;
    }

    *RETRIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
thread_local! {
    static TEST_RETRIES: std::cell::RefCell<Option<(bool, RequestRetrySnapshot)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct TestRetries(Option<(bool, RequestRetrySnapshot)>);

#[cfg(test)]
impl TestRetries {
    pub(crate) fn new(enabled: bool) -> Self {
        Self(
            TEST_RETRIES
                .with(|retries| retries.replace(Some((enabled, RequestRetrySnapshot::default())))),
        )
    }
}

#[cfg(test)]
impl Drop for TestRetries {
    fn drop(&mut self) {
        TEST_RETRIES.with(|retries| retries.replace(self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_snapshot_stays_bounded_across_event_volumes_and_repeated_polls() {
        for records in [1, 65_536] {
            let _metrics = TestRetries::new(true);
            for _ in 0..records {
                record(RetryEvent::StreamScheduled);
                record(RetryEvent::StreamDispatched);
                record(RetryEvent::TransportRetry);
            }
            record(RetryEvent::StreamExhausted);

            let expected = snapshot();
            assert_eq!(expected.stream_scheduled, records);
            assert_eq!(expected.stream_dispatched, records);
            assert_eq!(expected.stream_exhausted, 1);
            assert_eq!(expected.transport_retries, records);
            assert!(expected.latest_at.is_some());
            for _ in 0..50 {
                assert_eq!(snapshot(), expected);
            }

            let serialized = serde_json::to_value(expected).unwrap();
            assert_eq!(serialized.as_object().unwrap().len(), 5);
            assert_eq!(serialized["streamScheduled"], records);
            assert_eq!(serialized["streamDispatched"], records);
            assert_eq!(serialized["streamExhausted"], 1);
            assert_eq!(serialized["transportRetries"], records);
            assert!(serialized["latestAt"].is_string());
        }
    }

    #[test]
    fn recording_retries_while_diagnostics_are_disabled_keeps_an_empty_snapshot() {
        let _metrics = TestRetries::new(false);
        record(RetryEvent::StreamScheduled);
        record(RetryEvent::StreamDispatched);
        record(RetryEvent::StreamExhausted);
        record(RetryEvent::TransportRetry);
        assert_eq!(snapshot(), RequestRetrySnapshot::default());
    }
}
