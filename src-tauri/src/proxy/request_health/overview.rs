//! Read-only operational metrics for the Request Health status view.

use super::retries::{self, RequestRetrySnapshot};
use super::throughput::{self, ThroughputSnapshot};
use crate::app_config::AppType;
use crate::app_exit_monitor::{cockpit_lifecycle_snapshot, CockpitLifecycleSnapshot};
use crate::database::Database;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde::Serialize;
use uuid::Uuid;

const WINDOW_HOURS: i64 = 24;
const SECONDS_PER_HOUR: i64 = 3600;
const SCAN_LIMIT: usize = 4096;
const RECENT_FAILURE_LIMIT: usize = 12;

// The time index also orders equal timestamps by rowid. Apply the row budget
// before dropping imported sessions so even a busy import stays bounded.
const RECENT_LOGS_SQL: &str = "SELECT created_at, COALESCE(data_source, 'proxy') = 'proxy',
        status_code, error_message IS NOT NULL, latency_ms, first_token_ms,
        is_streaming, request_id, app_type, usage_unavailable
    FROM proxy_request_logs
    WHERE created_at BETWEEN ?1 AND ?2
    ORDER BY created_at DESC, rowid DESC
    LIMIT ?3";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestHealthOverview {
    captured_at: DateTime<Utc>,
    request_log: RequestLogSnapshot,
    throughput: Option<ThroughputSnapshot>,
    retries: Option<RequestRetrySnapshot>,
    lifecycle: CockpitLifecycleSnapshot,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestLogSnapshot {
    logging_enabled: Option<bool>,
    metrics: Option<RequestLogMetrics>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestLogMetrics {
    window_hours: i64,
    scan_limit: usize,
    sample_capped: bool,
    logged: usize,
    // Proxy log write times grouped into relative hours, oldest first.
    hourly_logged: [usize; WINDOW_HOURS as usize],
    failed: usize,
    usage_unavailable: usize,
    rate_limited: usize,
    server_errors: usize,
    latency_p95_ms: Option<i64>,
    first_token_p95_ms: Option<i64>,
    recent_failures: Vec<LoggedFailure>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LoggedFailure {
    request_id: Option<String>,
    app_type: String,
    at: DateTime<Utc>,
    status_code: i64,
    recorded_error: bool,
    streaming: bool,
    latency_ms: i64,
}

pub(crate) fn snapshot(
    db: &Database,
    throughput_minutes: Option<u16>,
) -> Result<RequestHealthOverview, String> {
    let throughput_minutes = throughput_minutes.unwrap_or(1);
    if !matches!(throughput_minutes, 1 | 60) {
        return Err("Throughput window must be 1 or 60 minutes".into());
    }
    let captured_at = Utc::now();
    let (request_log, throughput) = db.conn.lock().map_or_else(
        |_| (RequestLogSnapshot::default(), None),
        |conn| {
            let now = captured_at.timestamp();
            (
                read_request_log(&conn, now),
                throughput::snapshot(&conn, now, throughput_minutes).ok(),
            )
        },
    );
    Ok(RequestHealthOverview {
        captured_at,
        request_log,
        throughput,
        retries: crate::settings::current_request_health_diagnostics_active()
            .then(retries::snapshot),
        lifecycle: cockpit_lifecycle_snapshot(),
    })
}

fn read_request_log(conn: &Connection, now: i64) -> RequestLogSnapshot {
    // Read the saved standard-proxy setting without initializing or changing it.
    let logging_enabled = conn
        .query_row(
            "SELECT enable_logging FROM proxy_config WHERE app_type = 'claude'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok();
    RequestLogSnapshot {
        logging_enabled,
        metrics: request_log_metrics(conn, now).ok(),
    }
}

fn request_log_metrics(conn: &Connection, now: i64) -> rusqlite::Result<RequestLogMetrics> {
    let mut statement = conn.prepare_cached(RECENT_LOGS_SQL)?;
    let window_start = now - WINDOW_HOURS * SECONDS_PER_HOUR;
    let mut rows = statement.query(params![window_start, now, SCAN_LIMIT + 1])?;
    let mut metrics = RequestLogMetrics {
        window_hours: WINDOW_HOURS,
        scan_limit: SCAN_LIMIT,
        sample_capped: false,
        logged: 0,
        hourly_logged: [0; WINDOW_HOURS as usize],
        failed: 0,
        usage_unavailable: 0,
        rate_limited: 0,
        server_errors: 0,
        latency_p95_ms: None,
        first_token_p95_ms: None,
        recent_failures: Vec::new(),
    };
    let mut latencies = Vec::new();
    let mut first_tokens = Vec::new();
    for _ in 0..SCAN_LIMIT {
        let Some(row) = rows.next()? else {
            break;
        };
        if !row.get::<_, bool>(1)? {
            continue;
        }

        let created_at: i64 = row.get(0)?;
        // The query includes `now`. Count that final second in the last bucket.
        let bucket = ((created_at - window_start) / SECONDS_PER_HOUR).min(WINDOW_HOURS - 1);
        metrics.hourly_logged[bucket as usize] += 1;
        let status_code: i64 = row.get(2)?;
        let has_error: bool = row.get(3)?;
        let latency_ms: i64 = row.get(4)?;
        let first_token_ms: Option<i64> = row.get(5)?;
        metrics.logged += 1;
        if latency_ms >= 0 {
            latencies.push(latency_ms);
        }
        if let Some(first_token_ms) = first_token_ms.filter(|ms| *ms >= 0) {
            first_tokens.push(first_token_ms);
        }

        if (200..300).contains(&status_code) && !has_error {
            metrics.usage_unavailable += usize::from(row.get::<_, bool>(9)?);
            continue;
        }
        metrics.failed += 1;
        metrics.rate_limited += usize::from(status_code == 429);
        metrics.server_errors += usize::from((500..600).contains(&status_code));
        if metrics.recent_failures.len() < RECENT_FAILURE_LIMIT {
            if let Some(at) = DateTime::from_timestamp(created_at, 0) {
                // Only canonical usage IDs and recognized app identifiers cross
                // IPC. In particular the SQL never returns raw error messages.
                let request_id = Uuid::try_parse(row.get_ref(7)?.as_str().unwrap_or_default())
                    .ok()
                    .map(|id| id.to_string());
                let app_type = row.get_ref(8)?.as_str().unwrap_or_default();
                let app_type = (app_type.len() <= 32)
                    .then(|| app_type.parse::<AppType>().ok())
                    .flatten()
                    .map_or("unknown".into(), |app| app.as_str().into());
                metrics.recent_failures.push(LoggedFailure {
                    at,
                    request_id,
                    app_type,
                    status_code,
                    recorded_error: has_error,
                    streaming: row.get(6)?,
                    latency_ms,
                });
            }
        }
    }
    metrics.sample_capped = rows.next()?.is_some();
    metrics.latency_p95_ms = p95(&mut latencies);
    metrics.first_token_p95_ms = p95(&mut first_tokens);
    Ok(metrics)
}

fn p95(samples: &mut [i64]) -> Option<i64> {
    let index = (samples.len() * 95).div_ceil(100).checked_sub(1)?;
    Some(*samples.select_nth_unstable(index).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn overview_uses_proxy_rows_and_redacts_failure_details() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("UPDATE proxy_config SET enable_logging = 0")
            .unwrap();
        let usage_id = Uuid::new_v4().to_string();
        for (id, app, source, at, status, failure, latency, first_token) in [
            (
                &usage_id[..],
                "codex",
                "proxy",
                NOW,
                200,
                Some("fixture-private-error"),
                18,
                Some(10),
            ),
            (
                "fixture-private-id",
                "fixture-private-app",
                "proxy",
                NOW,
                429,
                None,
                12,
                None,
            ),
            ("upstream", "claude", "proxy", NOW - 1, 503, None, 30, None),
            ("ok", "codex", "proxy", NOW - 2, 201, None, 10, Some(8)),
            (
                "imported",
                "codex",
                "codex_session",
                NOW - 3,
                503,
                None,
                999,
                Some(999),
            ),
            (
                "old",
                "codex",
                "proxy",
                NOW - WINDOW_HOURS * 3600 - 1,
                503,
                None,
                999,
                Some(999),
            ),
            (
                "future",
                "codex",
                "proxy",
                NOW + 1,
                503,
                None,
                999,
                Some(999),
            ),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, app_type, provider_id, model,
                    data_source, created_at, status_code, error_message, latency_ms,
                    first_token_ms, is_streaming)
                 VALUES (?1, ?2, 'fixture-provider', 'fixture-model', ?3, ?4, ?5, ?6, ?7, ?8, 1)",
                params![id, app, source, at, status, failure, latency, first_token],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE proxy_request_logs SET usage_unavailable = 1 WHERE request_id IN ('ok', 'imported')",
            [],
        )
        .unwrap();

        let snapshot = read_request_log(&conn, NOW);
        assert_eq!(snapshot.logging_enabled, Some(false));
        let metrics = snapshot.metrics.unwrap();
        assert_eq!((metrics.logged, metrics.failed), (4, 3));
        assert_eq!(metrics.usage_unavailable, 1);
        assert_eq!((metrics.rate_limited, metrics.server_errors), (1, 1));
        assert_eq!(
            (metrics.latency_p95_ms, metrics.first_token_p95_ms),
            (Some(30), Some(10))
        );
        assert!(!metrics.sample_capped);
        let failures = serde_json::to_value(&metrics.recent_failures).unwrap();
        assert_eq!(failures[0]["statusCode"], 429);
        assert_eq!(failures[0]["appType"], "unknown");
        assert_eq!(failures[0]["requestId"], serde_json::Value::Null);
        assert_eq!(failures[1]["requestId"], usage_id);
        assert_eq!(failures[1]["statusCode"], 200);
        assert_eq!(failures[1]["recordedError"], true);
        assert!(!failures.to_string().contains("fixture-private"));
    }

    #[test]
    fn overview_groups_proxy_log_writes_into_relative_hours() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for (id, source, at) in [
            ("yesterday", "proxy", NOW - WINDOW_HOURS * SECONDS_PER_HOUR),
            ("prior-hour", "proxy", NOW - SECONDS_PER_HOUR - 1),
            ("hour-boundary", "proxy", NOW - SECONDS_PER_HOUR),
            ("current", "proxy", NOW),
            ("import", "codex_session", NOW),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, app_type, provider_id, model,
                    latency_ms, status_code, created_at, data_source)
                 VALUES (?1, 'codex', 'fixture', 'fixture', 0, 200, ?2, ?3)",
                params![id, at, source],
            )
            .unwrap();
        }

        let metrics = request_log_metrics(&conn, NOW).unwrap();
        let mut expected = [0; WINDOW_HOURS as usize];
        expected[0] = 1;
        expected[22] = 1;
        expected[23] = 2;
        assert_eq!(metrics.hourly_logged, expected);
        assert_eq!(metrics.logged, 4);
    }

    #[test]
    fn overview_bounds_the_index_scan_even_when_imports_dominate() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "WITH RECURSIVE history(id) AS (
                VALUES(1) UNION ALL SELECT id + 1 FROM history WHERE id < ?1
             )
             INSERT INTO proxy_request_logs (request_id, app_type, provider_id, model,
                 latency_ms, status_code, created_at, data_source)
             SELECT 'fixture-' || id, 'codex', 'fixture', 'fixture', id, 500, ?2,
                    CASE WHEN id % 2 = 0 THEN 'proxy' ELSE 'codex_session' END
             FROM history",
            params![SCAN_LIMIT * 2, NOW],
        )
        .unwrap();
        for _ in 0..3 {
            let metrics = request_log_metrics(&conn, NOW).unwrap();
            assert!(metrics.sample_capped);
            assert_eq!(
                (metrics.logged, metrics.failed),
                (SCAN_LIMIT / 2, SCAN_LIMIT / 2)
            );
            assert_eq!(metrics.recent_failures.len(), RECENT_FAILURE_LIMIT);
            assert_eq!(metrics.hourly_logged[23], SCAN_LIMIT / 2);
        }
        let query_plan: String = conn
            .query_row(
                &format!("EXPLAIN QUERY PLAN {RECENT_LOGS_SQL}"),
                params![NOW - WINDOW_HOURS * SECONDS_PER_HOUR, NOW, SCAN_LIMIT + 1],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            query_plan.contains("idx_request_logs_created_at"),
            "{query_plan}"
        );
    }

    #[test]
    fn overview_distinguishes_empty_logs_from_an_unavailable_source() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        let metrics = read_request_log(&conn, NOW).metrics.unwrap();
        assert_eq!(metrics.logged, 0);
        assert_eq!(metrics.latency_p95_ms, None);
        conn.execute("DROP TABLE proxy_request_logs", []).unwrap();
        assert!(read_request_log(&conn, NOW).metrics.is_none());
    }
}
