use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::hooks::{HookEvent, HookKind};
use super::scratch::ScratchCleanup;

pub(super) const WINDOW_HOURS: i64 = 24;
const WINDOW_SECONDS: i64 = WINDOW_HOURS * 3600;
const HOOK_RETENTION_SECONDS: i64 = 2 * WINDOW_SECONDS;
const SCRATCH_RETENTION_SECONDS: i64 = 90 * 24 * 3600;
const RECENT_LIMIT: i64 = 8;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS hook_events (
        kind TEXT NOT NULL,
        session TEXT NOT NULL,
        event_id TEXT NOT NULL,
        at INTEGER NOT NULL,
        role TEXT,
        PRIMARY KEY (kind, session, event_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS hook_event_time ON hook_events (at);
    CREATE TABLE IF NOT EXISTS scratch_runs (
        id TEXT PRIMARY KEY NOT NULL,
        started_at INTEGER NOT NULL,
        finished_at INTEGER,
        outcome TEXT,
        bytes_observed INTEGER,
        bytes_removed INTEGER,
        aggregated_at INTEGER
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS scratch_started_at ON scratch_runs (started_at);
    CREATE INDEX IF NOT EXISTS scratch_finished_at ON scratch_runs (finished_at);
    CREATE TABLE IF NOT EXISTS scratch_daily_aggregates (
        day TEXT PRIMARY KEY NOT NULL,
        removed INTEGER NOT NULL DEFAULT 0,
        already_absent INTEGER NOT NULL DEFAULT 0,
        failed INTEGER NOT NULL DEFAULT 0,
        removed_bytes INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
";

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Activity {
    last_hook_at: Option<i64>,
    agents_started: u64,
    agents_with_stop: u64,
    spawn_calls: u64,
    history_fork_requests: u64,
    app_build_requests: u64,
    shared_cleanup_requests: u64,
    recent_agents: Vec<RecentAgent>,
    recent_flags: Vec<RecentFlag>,
    scratch: ScratchCounts,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecentAgent {
    id: String,
    role: Option<String>,
    started_at: Option<i64>,
    stopped_at: Option<i64>,
}

#[derive(Debug, Serialize)]
struct RecentFlag {
    session: String,
    at: i64,
    kind: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScratchCounts {
    started: u64,
    removed: u64,
    already_absent: u64,
    failed: u64,
    unconfirmed: u64,
    previous_removed: u64,
    saved_bytes: u64,
    previous_saved_bytes: u64,
    current_removed_bytes: u64,
    previous_removed_bytes: u64,
    retained_removed: u64,
    retained_removed_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScratchOutcome {
    Removed,
    AlreadyAbsent,
    Failed,
}

fn database_error(error: rusqlite::Error) -> String {
    format!("Could not read or record local agent activity ({error}).")
}

fn open(path: &Path, flags: OpenFlags) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, flags).map_err(database_error)?;
    conn.busy_timeout(Duration::from_millis(750))
        .map_err(database_error)?;
    Ok(conn)
}

fn write(
    path: &Path,
    now: i64,
    work: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("The local agent activity directory is unavailable.")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut conn = open(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    let transaction = conn.transaction().map_err(database_error)?;
    transaction.execute_batch(SCHEMA).map_err(database_error)?;
    for column in ["bytes_observed", "bytes_removed", "aggregated_at"] {
        let exists = transaction
            .prepare("SELECT 1 FROM pragma_table_info('scratch_runs') WHERE name = ?1")
            .map_err(database_error)?
            .exists([column])
            .map_err(database_error)?;
        if !exists {
            transaction
                .execute_batch(&format!(
                    "ALTER TABLE scratch_runs ADD COLUMN {column} INTEGER"
                ))
                .map_err(database_error)?;
        }
    }
    let hook_cutoff = now - HOOK_RETENTION_SECONDS;
    transaction
        .execute("DELETE FROM hook_events WHERE at <= ?1", [hook_cutoff])
        .map_err(database_error)?;
    work(&transaction).map_err(database_error)?;
    aggregate_expired_scratch(&transaction, now - SCRATCH_RETENTION_SECONDS)
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)
}

fn aggregate_expired_scratch(conn: &Connection, cutoff: i64) -> rusqlite::Result<()> {
    let mut rows = conn.prepare(
        "SELECT finished_at, outcome, bytes_removed
         FROM scratch_runs
         WHERE finished_at IS NOT NULL AND finished_at <= ?1 AND aggregated_at IS NULL",
    )?;
    let mut grouped = BTreeMap::<String, (i64, i64, i64, i64)>::new();
    for row in rows.query_map([cutoff], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    })? {
        let (finished_at, outcome, bytes_removed) = row?;
        let day = chrono::DateTime::from_timestamp(finished_at, 0)
            .map(|timestamp| timestamp.date_naive().to_string())
            .unwrap_or_else(|| "1970-01-01".to_string());
        let entry = grouped.entry(day).or_default();
        match outcome.as_deref() {
            Some("removed") => {
                entry.0 += 1;
                entry.3 += bytes_removed.unwrap_or(0);
            }
            Some("absent") => entry.1 += 1,
            Some("failed") => entry.2 += 1,
            _ => {}
        }
    }
    for (day, (removed, already_absent, failed, removed_bytes)) in grouped {
        conn.execute(
            "INSERT INTO scratch_daily_aggregates
                (day, removed, already_absent, failed, removed_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(day) DO UPDATE SET
                removed = scratch_daily_aggregates.removed + excluded.removed,
                already_absent = scratch_daily_aggregates.already_absent + excluded.already_absent,
                failed = scratch_daily_aggregates.failed + excluded.failed,
                removed_bytes = scratch_daily_aggregates.removed_bytes + excluded.removed_bytes",
            params![day, removed, already_absent, failed, removed_bytes],
        )?;
    }
    conn.execute(
        "UPDATE scratch_runs SET aggregated_at = ?1
         WHERE finished_at IS NOT NULL AND finished_at <= ?2 AND aggregated_at IS NULL",
        params![cutoff, cutoff],
    )?;
    conn.execute(
        "DELETE FROM scratch_runs WHERE finished_at IS NOT NULL AND finished_at <= ?1",
        [cutoff],
    )?;
    Ok(())
}

fn reference(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

pub(super) fn record_hook(path: &Path, event: &HookEvent, now: i64) -> Result<(), String> {
    let kind = match event.kind {
        HookKind::Ready => "ready",
        HookKind::Started => "started",
        HookKind::Stopped => "stopped",
        HookKind::Spawn => "spawn",
        HookKind::HistoryFork => "historyFork",
        HookKind::AppBuild => "appBuild",
        HookKind::SharedCleanup => "sharedCleanup",
    };
    write(path, now, |conn| {
        conn.execute(
            "INSERT INTO hook_events (kind, session, event_id, at, role)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(kind, session, event_id) DO UPDATE SET at = excluded.at
             WHERE excluded.kind IN ('ready', 'stopped') AND excluded.at > hook_events.at",
            params![
                kind,
                reference(&event.session),
                reference(&event.id),
                now,
                event.role
            ],
        )?;
        Ok(())
    })
}

pub(super) fn begin_scratch(path: &Path, id: &str, now: i64) -> Result<(), String> {
    write(path, now, |conn| {
        conn.execute(
            "INSERT INTO scratch_runs (id, started_at) VALUES (?1, ?2)",
            (id, now),
        )?;
        Ok(())
    })
}

pub(super) fn finish_scratch(
    path: &Path,
    id: &str,
    now: i64,
    cleanup: ScratchCleanup,
) -> Result<(), String> {
    let outcome = match cleanup.outcome {
        ScratchOutcome::Removed => "removed",
        ScratchOutcome::AlreadyAbsent => "absent",
        ScratchOutcome::Failed => "failed",
    };
    write(path, now, |conn| {
        let changed = conn.execute(
            "UPDATE scratch_runs SET finished_at = ?1, outcome = ?2, bytes_observed = ?3, bytes_removed = ?4, aggregated_at = ?1 WHERE id = ?5 AND finished_at IS NULL",
            params![now, outcome, cleanup.bytes_observed, cleanup.bytes_removed, id],
        )?;
        if changed == 1 {
            let day = chrono::DateTime::from_timestamp(now, 0)
                .map(|timestamp| timestamp.date_naive().to_string())
                .unwrap_or_else(|| "1970-01-01".to_string());
            conn.execute(
                "INSERT INTO scratch_daily_aggregates
                    (day, removed, already_absent, failed, removed_bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(day) DO UPDATE SET
                    removed = scratch_daily_aggregates.removed + excluded.removed,
                    already_absent = scratch_daily_aggregates.already_absent + excluded.already_absent,
                    failed = scratch_daily_aggregates.failed + excluded.failed,
                    removed_bytes = scratch_daily_aggregates.removed_bytes + excluded.removed_bytes",
                params![
                    day,
                    i64::from(outcome == "removed"),
                    i64::from(outcome == "absent"),
                    i64::from(outcome == "failed"),
                    if outcome == "removed" {
                        cleanup.bytes_removed.unwrap_or(0)
                    } else {
                        0
                    },
                ],
            )?;
        }
        Ok(())
    })
}

pub(super) fn snapshot(path: &Path, now: i64) -> Result<Activity, String> {
    match fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Activity::default()),
        Err(error) => return Err(error.to_string()),
    }
    let mut conn = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(database_error)?;
    let mut activity = snapshot_hooks(&tx, now).map_err(database_error)?;
    activity.scratch = snapshot_scratch(&tx, now).map_err(database_error)?;
    tx.commit().map_err(database_error)?;
    Ok(activity)
}

fn snapshot_hooks(conn: &Connection, now: i64) -> rusqlite::Result<Activity> {
    let start = now - WINDOW_SECONDS;
    let last_hook_at = conn.query_row(
        "SELECT MAX(at) FROM hook_events WHERE at > ?1 AND at <= ?2",
        (now - HOOK_RETENTION_SECONDS, now),
        |row| row.get(0),
    )?;
    let mut activity = Activity {
        last_hook_at,
        ..Activity::default()
    };
    let mut counts = conn.prepare(
        "SELECT kind, count(*) FROM hook_events WHERE at > ?1 AND at <= ?2 GROUP BY kind",
    )?;
    let counts = counts.query_map((start, now), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
    })?;
    for count in counts {
        let (kind, count) = count?;
        match kind.as_str() {
            "started" => activity.agents_started = count,
            "stopped" => activity.agents_with_stop = count,
            "spawn" => activity.spawn_calls += count,
            "historyFork" => {
                activity.spawn_calls += count;
                activity.history_fork_requests = count;
            }
            "appBuild" => activity.app_build_requests = count,
            "sharedCleanup" => activity.shared_cleanup_requests = count,
            _ => {}
        }
    }

    let mut agents = conn.prepare(
        "SELECT substr(event_id, 1, 12), MAX(role),
                MAX(CASE WHEN kind = 'started' THEN at END),
                MAX(CASE WHEN kind = 'stopped' THEN at END)
         FROM hook_events
         WHERE kind IN ('started', 'stopped') AND at > ?1 AND at <= ?2
         GROUP BY session, event_id
         HAVING MAX(at) > ?3
         ORDER BY MAX(at) DESC, session, event_id
         LIMIT ?4",
    )?;
    activity.recent_agents = agents
        .query_map(
            (now - HOOK_RETENTION_SECONDS, now, start, RECENT_LIMIT),
            |row| {
                Ok(RecentAgent {
                    id: row.get(0)?,
                    role: row.get(1)?,
                    started_at: row.get(2)?,
                    stopped_at: row.get(3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut flags = conn.prepare(
        "SELECT substr(session, 1, 12), at, kind
         FROM hook_events
         WHERE at > ?1 AND at <= ?2 AND kind IN ('historyFork', 'appBuild', 'sharedCleanup')
         ORDER BY at DESC, session, event_id
         LIMIT ?3",
    )?;
    activity.recent_flags = flags
        .query_map((start, now, RECENT_LIMIT), |row| {
            Ok(RecentFlag {
                session: row.get(0)?,
                at: row.get(1)?,
                kind: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(activity)
}

fn snapshot_scratch(conn: &Connection, now: i64) -> rusqlite::Result<ScratchCounts> {
    let start = now - WINDOW_SECONDS;
    let has_byte_columns = conn.query_row(
        "SELECT COUNT(*) = 2 FROM pragma_table_info('scratch_runs') WHERE name IN ('bytes_observed', 'bytes_removed')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let mut scratch = conn.query_row(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE finished_at IS NULL)
         FROM scratch_runs WHERE started_at > ?1 AND started_at <= ?2",
        (start, now),
        |row| {
            Ok(ScratchCounts {
                started: row.get(0)?,
                unconfirmed: row.get(1)?,
                ..ScratchCounts::default()
            })
        },
    )?;
    let terminal_query = if has_byte_columns {
        "SELECT COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'removed'),
                COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'absent'),
                COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'failed'),
                COUNT(*) FILTER (WHERE finished_at <= ?1 AND outcome = 'removed'),
                COALESCE(SUM(bytes_removed) FILTER (WHERE finished_at > ?1 AND outcome = 'removed'), 0),
                COALESCE(SUM(bytes_removed) FILTER (WHERE finished_at <= ?1 AND outcome = 'removed'), 0)
         FROM scratch_runs WHERE finished_at > ?2 AND finished_at <= ?3"
    } else {
        "SELECT COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'removed'),
                COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'absent'),
                COUNT(*) FILTER (WHERE finished_at > ?1 AND outcome = 'failed'),
                COUNT(*) FILTER (WHERE finished_at <= ?1 AND outcome = 'removed'),
                0, 0
         FROM scratch_runs WHERE finished_at > ?2 AND finished_at <= ?3"
    };
    let mut scratch = conn.query_row(
        terminal_query,
        (start, now - HOOK_RETENTION_SECONDS, now),
        |row| {
            scratch.removed = row.get(0)?;
            scratch.already_absent = row.get(1)?;
            scratch.failed = row.get(2)?;
            scratch.previous_removed = row.get(3)?;
            scratch.saved_bytes = row.get(4)?;
            scratch.previous_saved_bytes = row.get(5)?;
            scratch.current_removed_bytes = scratch.saved_bytes;
            scratch.previous_removed_bytes = scratch.previous_saved_bytes;
            Ok(scratch)
        },
    )?;
    let has_daily_table = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'scratch_daily_aggregates')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if has_daily_table {
        conn.query_row(
            "SELECT COALESCE(SUM(removed), 0), COALESCE(SUM(removed_bytes), 0)
             FROM scratch_daily_aggregates",
            [],
            |row| {
                scratch.retained_removed = row.get(0)?;
                scratch.retained_removed_bytes = row.get(1)?;
                Ok(())
            },
        )?;
    }
    Ok(scratch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_count_real_terminal_outcomes_in_their_own_window() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("activity.sqlite");
        let now = 1_000_000;
        let start = now - WINDOW_SECONDS;
        assert_eq!(snapshot(&path, now).unwrap().scratch.started, 0);
        assert!(!path.exists());
        for (id, started, terminal) in [
            (
                "previous",
                start - 1,
                Some((start, ScratchOutcome::Removed)),
            ),
            (
                "straddles",
                start,
                Some((start + 1, ScratchOutcome::Removed)),
            ),
            (
                "absent",
                start + 1,
                Some((start + 2, ScratchOutcome::AlreadyAbsent)),
            ),
            (
                "failed",
                start + 2,
                Some((start + 3, ScratchOutcome::Failed)),
            ),
            ("interrupted", start + 3, None),
        ] {
            begin_scratch(&path, id, started).unwrap();
            if let Some((finished, outcome)) = terminal {
                finish_scratch(
                    &path,
                    id,
                    finished,
                    ScratchCleanup {
                        outcome,
                        bytes_observed: None,
                        bytes_removed: None,
                    },
                )
                .unwrap();
            }
        }
        finish_scratch(
            &path,
            "absent",
            now,
            ScratchCleanup {
                outcome: ScratchOutcome::Removed,
                bytes_observed: None,
                bytes_removed: None,
            },
        )
        .unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE scratch_runs SET bytes_observed = 7, bytes_removed = 7 WHERE id = 'previous'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE scratch_runs SET bytes_observed = 12, bytes_removed = 12 WHERE id = 'straddles'",
            [],
        )
        .unwrap();
        let activity = snapshot(&path, now).unwrap();
        assert_eq!(activity.scratch.started, 3);
        assert_eq!(activity.scratch.removed, 1);
        assert_eq!(activity.scratch.previous_removed, 1);
        assert_eq!(activity.scratch.already_absent, 1);
        assert_eq!(activity.scratch.failed, 1);
        assert_eq!(activity.scratch.unconfirmed, 1);
        assert_eq!(activity.scratch.saved_bytes, 12);
        assert_eq!(activity.scratch.previous_saved_bytes, 7);
        assert_eq!(activity.scratch.current_removed_bytes, 12);
        assert_eq!(activity.scratch.previous_removed_bytes, 7);
    }

    #[test]
    fn old_terminal_receipts_roll_up_once_and_old_unfinished_receipts_remain() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("activity.sqlite");
        let now = 100 * 24 * 3600;
        let cutoff = now - SCRATCH_RETENTION_SECONDS;

        begin_scratch(&path, "old-terminal", cutoff - 1).unwrap();
        finish_scratch(
            &path,
            "old-terminal",
            cutoff,
            ScratchCleanup {
                outcome: ScratchOutcome::Removed,
                bytes_observed: Some(11),
                bytes_removed: Some(11),
            },
        )
        .unwrap();
        begin_scratch(&path, "old-unfinished", cutoff - 1).unwrap();

        write(&path, now, |_| Ok(())).unwrap();

        let conn = Connection::open(&path).unwrap();
        let details: i64 = conn
            .query_row("SELECT COUNT(*) FROM scratch_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(details, 1, "unfinished receipt remains for forensic review");
        let (removed, bytes): (i64, i64) = conn
            .query_row(
                "SELECT removed, removed_bytes FROM scratch_daily_aggregates",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((removed, bytes), (1, 11));

        write(&path, now, |_| Ok(())).unwrap();
        let (removed_again, bytes_again): (i64, i64) = conn
            .query_row(
                "SELECT removed, removed_bytes FROM scratch_daily_aggregates",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((removed_again, bytes_again), (1, 11));
    }

    #[test]
    fn duplicate_finish_does_not_double_count_daily_aggregate() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("activity.sqlite");
        begin_scratch(&path, "once", 1_000).unwrap();
        let cleanup = ScratchCleanup {
            outcome: ScratchOutcome::Removed,
            bytes_observed: Some(5),
            bytes_removed: Some(5),
        };
        finish_scratch(&path, "once", 1_001, cleanup).unwrap();
        finish_scratch(&path, "once", 1_002, cleanup).unwrap();
        let conn = Connection::open(&path).unwrap();
        let (removed, bytes): (i64, i64) = conn
            .query_row(
                "SELECT removed, removed_bytes FROM scratch_daily_aggregates",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((removed, bytes), (1, 5));
    }

    #[test]
    fn hook_events_deduplicate_and_keep_only_redacted_recent_references() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("activity.sqlite");
        let now = 1_000_000;
        for (kind, session, id, at) in [
            (HookKind::Started, "parent-id", "child-id", now - 70),
            (HookKind::Started, "parent-id", "child-id", now - 69),
            (HookKind::HistoryFork, "child-id", "tool-call-id", now - 65),
            (HookKind::HistoryFork, "child-id", "tool-call-id", now - 64),
            (HookKind::Spawn, "parent-id", "other-call-id", now - 60),
            (HookKind::Stopped, "parent-id", "child-id", now - 50),
            (HookKind::Stopped, "parent-id", "child-id", now - 25),
            (HookKind::Ready, "parent-id", "parent-id", now),
        ] {
            record_hook(
                &path,
                &HookEvent {
                    kind,
                    session: session.into(),
                    id: id.into(),
                    role: None,
                },
                at,
            )
            .unwrap();
        }
        let activity = snapshot(&path, now).unwrap();
        assert_eq!(activity.last_hook_at, Some(now));
        assert_eq!(activity.agents_started, 1);
        assert_eq!(activity.agents_with_stop, 1);
        assert_eq!(activity.spawn_calls, 2);
        assert_eq!(activity.history_fork_requests, 1);
        assert_eq!(
            activity.recent_flags[0].session,
            activity.recent_agents[0].id
        );
        assert_eq!(activity.recent_agents[0].started_at, Some(now - 70));
        assert_eq!(activity.recent_agents[0].stopped_at, Some(now - 25));
        assert!(!serde_json::to_string(&activity)
            .unwrap()
            .contains("child-id"));
    }
}
