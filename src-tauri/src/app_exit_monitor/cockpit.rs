use super::{log_dir_path, PreviousRunClassification, RunMarker};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const HISTORY_FILE: &str = "app-lifecycle-observations.json";
const MAX_OBSERVATIONS: usize = 128;
const MAX_HISTORY_BYTES: u64 = 64 * 1024;
const RECENT_EVENT_LIMIT: usize = 20;
const HISTORY_LOCK_WAIT: Duration = Duration::from_millis(20);
const HISTORY_LOCK_POLL: Duration = Duration::from_millis(2);

static CURRENT_RUN: OnceLock<CurrentRun> = OnceLock::new();
static MISSED_OBSERVATION: AtomicBool = AtomicBool::new(false);

struct CurrentRun {
    id: String,
    started: Instant,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Startup,
    RuntimeReady,
    UncleanExit,
    ForcedExit,
    Panic,
}

impl Kind {
    fn exit_evidence_strength(self) -> u8 {
        match self {
            Self::Startup | Self::RuntimeReady => 0,
            Self::Panic => 1,
            Self::UncleanExit => 2,
            Self::ForcedExit => 3,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Observation {
    run_id: String,
    at: DateTime<Utc>,
    kind: Kind,
    duration_ms: Option<u64>,
}

impl Observation {
    fn new(run_id: String, kind: Kind, at: DateTime<Utc>, duration_ms: Option<u64>) -> Self {
        Self {
            run_id,
            at,
            kind,
            duration_ms,
        }
    }
}

#[derive(Deserialize, Default, Serialize)]
struct Journal {
    history_truncated: bool,
    observations: Vec<Observation>,
}

impl Journal {
    fn record(&mut self, observation: Observation) {
        let strength = observation.kind.exit_evidence_strength();
        let existing = self.observations.iter().position(|record| {
            record.run_id == observation.run_id
                && (record.kind == observation.kind
                    || (strength > 0 && record.kind.exit_evidence_strength() > 0))
        });
        if let Some(index) = existing {
            if self.observations[index].kind.exit_evidence_strength() >= strength {
                return;
            }
            self.observations.remove(index);
        }
        self.observations.push(observation);
        let excess = self.observations.len().saturating_sub(MAX_OBSERVATIONS);
        if excess > 0 {
            self.observations.drain(..excess);
            self.history_truncated = true;
        }
    }

    fn snapshot(&self, missed_observation: bool) -> LifecycleHistory {
        let mut history = LifecycleHistory {
            oldest_at: self.observations.first().map(|event| event.at),
            history_truncated: self.history_truncated || missed_observation,
            ..LifecycleHistory::default()
        };
        for event in &self.observations {
            match event.kind {
                Kind::Startup => {
                    history.starts += 1;
                    history.latest_start_at = Some(event.at);
                }
                Kind::RuntimeReady => {
                    history.runtime_ready += 1;
                    history.latest_ready_at = Some(event.at);
                    history.latest_startup_ms = event.duration_ms;
                }
                Kind::UncleanExit => history.unclean_exits += 1,
                Kind::ForcedExit => history.forced_exits += 1,
                Kind::Panic => {}
            }
        }
        history.recent_events = self
            .observations
            .iter()
            .rev()
            .take(RECENT_EVENT_LIMIT)
            .map(|event| LifecycleEvent {
                at: event.at,
                kind: event.kind,
                duration_ms: event.duration_ms,
            })
            .collect();
        history
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct LifecycleHistory {
    starts: usize,
    runtime_ready: usize,
    unclean_exits: usize,
    forced_exits: usize,
    latest_start_at: Option<DateTime<Utc>>,
    latest_ready_at: Option<DateTime<Utc>>,
    latest_startup_ms: Option<u64>,
    recent_events: Vec<LifecycleEvent>,
    oldest_at: Option<DateTime<Utc>>,
    history_truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LifecycleEvent {
    at: DateTime<Utc>,
    kind: Kind,
    duration_ms: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CockpitLifecycleSnapshot {
    history: Option<LifecycleHistory>,
    recovery: crate::watchdog::CockpitRecoveryStatus,
}

pub(crate) fn cockpit_lifecycle_snapshot() -> CockpitLifecycleSnapshot {
    let history = read_journal(&history_path())
        .ok()
        .flatten()
        .map(|journal| journal.snapshot(MISSED_OBSERVATION.load(Ordering::Relaxed)));
    CockpitLifecycleSnapshot {
        history,
        recovery: crate::watchdog::cockpit_recovery_status(),
    }
}

pub(super) fn record_startup(
    marker: &RunMarker,
    previous: Option<&RunMarker>,
    classification: PreviousRunClassification,
) {
    let started = Instant::now();
    let run_id = run_id(marker);
    if CURRENT_RUN
        .set(CurrentRun {
            id: run_id.clone(),
            started,
        })
        .is_err()
    {
        return;
    }

    let at = Utc::now();
    let previous_exit = previous
        .filter(|_| classification.allows_crash_recovery())
        .map(|marker| Observation::new(self::run_id(marker), Kind::UncleanExit, at, None));
    let startup = Observation::new(run_id, Kind::Startup, at, None);
    record_observations(previous_exit.into_iter().chain([startup]), false);
}

pub(crate) fn record_runtime_ready() {
    record_current_run(Kind::RuntimeReady);
}

pub(super) fn record_forced_exit() {
    record_current_run(Kind::ForcedExit);
}

pub(super) fn record_panic() {
    record_current_run(Kind::Panic);
}

fn record_current_run(kind: Kind) {
    if let Some(run) = CURRENT_RUN.get() {
        let duration_ms = (kind == Kind::RuntimeReady)
            .then(|| u64::try_from(run.started.elapsed().as_millis()).unwrap_or(u64::MAX));
        let event = Observation::new(run.id.clone(), kind, Utc::now(), duration_ms);
        // The panic hook can be called while the same thread holds the journal lock.
        record_observations([event], kind == Kind::Panic);
    }
}

fn run_id(marker: &RunMarker) -> String {
    let mut digest = Sha256::new();
    digest.update(marker.pid.to_le_bytes());
    digest.update(
        marker
            .process_started_at_ticks
            .unwrap_or_default()
            .to_le_bytes(),
    );
    digest.update(marker.started_at.as_bytes());
    hex::encode(digest.finalize())
}

fn history_path() -> PathBuf {
    log_dir_path().join(HISTORY_FILE)
}

fn read_journal(path: &Path) -> io::Result<Option<Journal>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_HISTORY_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_HISTORY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lifecycle history exceeds its byte limit",
        ));
    }
    let journal: Journal = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if journal.observations.len() > MAX_OBSERVATIONS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "lifecycle history exceeds its observation limit",
        ));
    }
    Ok(Some(journal))
}

fn write_observations(
    path: &Path,
    observations: impl IntoIterator<Item = Observation>,
    lock_wait: Duration,
    missed_observation: bool,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // A separate persistent lock file protects read-modify-replace across processes.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("json.lock"))?;
    lock_history_writer(&lock, lock_wait)?;
    let mut journal = match read_journal(path) {
        Ok(journal) => journal.unwrap_or_default(),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Journal {
            history_truncated: true,
            ..Journal::default()
        },
        Err(error) => return Err(error),
    };
    journal.history_truncated |= missed_observation;
    for observation in observations {
        journal.record(observation);
    }
    let bytes = serde_json::to_vec(&journal).map_err(io::Error::other)?;
    crate::config::atomic_write_private(path, &bytes).map_err(io::Error::other)
}

fn lock_history_writer(lock: &File, wait: Duration) -> io::Result<()> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => {
                let remaining = wait.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                std::thread::sleep(HISTORY_LOCK_POLL.min(remaining));
            }
        }
    }
}

fn record_observations(observations: impl IntoIterator<Item = Observation>, from_panic_hook: bool) {
    let missed = MISSED_OBSERVATION.load(Ordering::Relaxed);
    let lock_wait = if from_panic_hook {
        Duration::ZERO
    } else {
        HISTORY_LOCK_WAIT
    };
    if write_observations(&history_path(), observations, lock_wait, missed).is_err() {
        MISSED_OBSERVATION.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(run_id: impl ToString, kind: Kind, second: i64) -> Observation {
        Observation::new(
            run_id.to_string(),
            kind,
            DateTime::from_timestamp(second, 0).unwrap(),
            (kind == Kind::RuntimeReady).then_some(1250),
        )
    }

    #[test]
    fn lifecycle_projection_deduplicates_previous_run_evidence_and_redacts_identity() {
        let mut journal = Journal::default();
        for observation in [
            event("fixture-run-a", Kind::Startup, 1),
            event("fixture-run-a", Kind::RuntimeReady, 2),
            event("fixture-run-a", Kind::Panic, 3),
            event("fixture-run-a", Kind::UncleanExit, 4),
            event("fixture-run-a", Kind::UncleanExit, 5),
            event("fixture-run-b", Kind::Startup, 6),
            event("fixture-run-b", Kind::ForcedExit, 7),
            event("fixture-run-b", Kind::UncleanExit, 8),
            event("fixture-run-c", Kind::Startup, 9),
            event("fixture-run-c", Kind::Panic, 10),
        ] {
            journal.record(observation);
        }
        let value = serde_json::to_value(journal.snapshot(false)).unwrap();
        assert_eq!(value["starts"], 3);
        assert_eq!(value["runtimeReady"], 1);
        assert_eq!(value["uncleanExits"], 1);
        assert_eq!(value["forcedExits"], 1);
        assert_eq!(value["latestStartAt"], "1970-01-01T00:00:09Z");
        assert_eq!(value["latestReadyAt"], "1970-01-01T00:00:02Z");
        assert_eq!(value["latestStartupMs"], 1250);
        assert_eq!(value["oldestAt"], "1970-01-01T00:00:01Z");
        assert_eq!(value["historyTruncated"], false);
        let events = value["recentEvents"].as_array().unwrap();
        assert_eq!(events.len(), 7);
        assert_eq!(
            events[0],
            serde_json::json!({
                "at": "1970-01-01T00:00:10Z",
                "kind": "panic",
                "durationMs": null,
            })
        );
        assert!(!value.to_string().contains("fixture-run"));
    }

    #[test]
    fn lifecycle_journal_limits_retention_and_preserves_missing_data_signal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE);
        assert!(read_journal(&path).unwrap().is_none());

        for bytes in [b"interrupted write".to_vec(), vec![b' '; 65 * 1024]] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(
                read_journal(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
            write_observations(
                &path,
                [event("recovered", Kind::Startup, 0)],
                HISTORY_LOCK_WAIT,
                false,
            )
            .unwrap();
            let history = read_journal(&path).unwrap().unwrap().snapshot(false);
            assert!(history.history_truncated);
            assert_eq!(history.starts, 1);
        }

        let observations = (1..=MAX_OBSERVATIONS + 1).map(|i| event(i, Kind::Startup, i as i64));
        write_observations(&path, observations, HISTORY_LOCK_WAIT, false).unwrap();
        let history = read_journal(&path).unwrap().unwrap().snapshot(false);
        assert_eq!(history.starts, MAX_OBSERVATIONS);
        assert_eq!(history.recent_events.len(), RECENT_EVENT_LIMIT);
        assert_eq!(history.oldest_at.unwrap().timestamp(), 2);
        assert!(history.history_truncated);
    }

    #[test]
    fn concurrent_lifecycle_writers_preserve_both_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE);
        let writers = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for i in 1..=2 {
                let path = &path;
                let writers = &writers;
                scope.spawn(move || {
                    writers.wait();
                    write_observations(
                        path,
                        [
                            event(i, Kind::Startup, i),
                            event(i, Kind::RuntimeReady, i + 2),
                        ],
                        Duration::from_secs(2),
                        false,
                    )
                    .unwrap();
                });
            }
        });
        let history = read_journal(&path).unwrap().unwrap().snapshot(false);
        assert_eq!(history.starts, 2);
        assert_eq!(history.runtime_ready, 2);
        assert!(!history.history_truncated);
    }

    #[test]
    fn lifecycle_contention_times_out_and_leaves_existing_owner_in_control() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path.with_extension("json.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            for wait in [Duration::ZERO, HISTORY_LOCK_WAIT] {
                let result =
                    write_observations(&path, [event("fixture", Kind::Startup, 1)], wait, false);
                send.send(result.unwrap_err().kind()).unwrap();
            }
            assert!(read_journal(&path).unwrap().is_none());
        });
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(2)).unwrap(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(2)).unwrap(),
            io::ErrorKind::WouldBlock
        );
        writer.join().unwrap();
    }
}
