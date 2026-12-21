//! Read-only operational metrics for the Request Health status view.

use super::failure::{FailureCode, FailureSource};
use super::retries::{self, RequestRetrySnapshot};
use super::runtime::{self, HistoryScopeObservation, RequestRuntimeTelemetry};
use super::throughput::{self, ThroughputSnapshot};
use super::{logged_codex_agent_role, provider_display_name, safe_label, RequestHealthAgentScope};
use crate::app_config::AppType;
use crate::app_exit_monitor::{cockpit_lifecycle_snapshot, CockpitLifecycleSnapshot};
use crate::database::Database;
use crate::proxy::codex_error_capture::redact;
use crate::proxy::provider_router::CodexAdmissionSnapshot;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use uuid::Uuid;

const WINDOW_HOURS: i64 = 24;
const SECONDS_PER_HOUR: i64 = 3600;
const SCAN_LIMIT: usize = 4096;
const RECENT_FAILURE_LIMIT: usize = 12;

// The time index also orders equal timestamps by rowid. Apply the row budget
// before dropping imported sessions so even a busy import stays bounded.
const RECENT_LOGS_SQL: &str = "SELECT created_at, COALESCE(data_source, 'proxy') = 'proxy',
        status_code, error_message, latency_ms, first_token_ms,
        is_streaming, request_id, app_type, usage_unavailable, session_id,
        provider_id, model, request_model, duration_ms, input_tokens, output_tokens,
        failure_source, failure_code, upstream_status, request_health_trace, codex_effort_telemetry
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
    context_integrity: ContextIntegrity,
    runtime: RuntimeSnapshot,
    retries: Option<RequestRetrySnapshot>,
    lifecycle: CockpitLifecycleSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission: Option<CodexAdmissionSnapshot>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentCohorts<T> {
    main: T,
    #[serde(rename = "subAgent")]
    sub_agent: T,
    unknown: T,
}

impl<T> AgentCohorts<T> {
    fn for_role_mut(&mut self, is_subagent: Option<bool>) -> &mut T {
        match is_subagent {
            Some(false) => &mut self.main,
            Some(true) => &mut self.sub_agent,
            None => &mut self.unknown,
        }
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestHealthCohort {
    request_count: usize,
    successful_requests: usize,
    failed_requests: usize,
    rate_limited: usize,
    capacity_errors: usize,
    local_queue: usize,
    latency_p95_ms: Option<i64>,
    first_token_p95_ms: Option<i64>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextIntegrity {
    marked_children: usize,
    scope_observed_requests: Option<u64>,
    own_thread_requests: Option<u64>,
    legacy_scope_requests: Option<u64>,
    missing_or_ambiguous_requests: Option<u64>,
    history_observed_requests: Option<u64>,
    restored_items: Option<u64>,
    enriched_items: Option<u64>,
    duplicate_observed_requests: Option<u64>,
    exact_duplicates_dropped: Option<u64>,
    task_observed_requests: Option<u64>,
    tasks_forwarded: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeCohort {
    requests: Option<u64>,
    attempted_requests: Option<u64>,
    upstream_attempts: Option<u64>,
    upstream_responses: Option<u64>,
    replay_bytes: Option<u64>,
    upstream_successes: Option<u64>,
    upstream429s: Option<u64>,
    capacity_events: Option<u64>,
    admission_observed_requests: Option<u64>,
    queue_wait_p95_ms: Option<u64>,
    admission_acquisitions: Option<u64>,
    admission_reacquisitions: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeSnapshot {
    captured_at: DateTime<Utc>,
    started_at: DateTime<Utc>,
    retained_requests: usize,
    limit: usize,
    sample_capped: bool,
    diagnostics_enabled: bool,
    cohorts: AgentCohorts<RuntimeCohort>,
}

fn add_observed(total: &mut Option<u64>, observation: Option<u64>) {
    if let Some(value) = observation {
        *total = Some(total.unwrap_or_default().saturating_add(value));
    }
}

fn project_runtime(source: runtime::RequestRuntimeSnapshot) -> (RuntimeSnapshot, ContextIntegrity) {
    let mut cohorts = AgentCohorts::<RuntimeCohort>::default();
    if source.diagnostics_enabled && !source.requests.is_empty() {
        cohorts.main.requests = Some(0);
        cohorts.sub_agent.requests = Some(0);
        cohorts.unknown.requests = Some(0);
    }
    let mut context = ContextIntegrity::default();
    let mut waits = [Vec::new(), Vec::new(), Vec::new()];
    // The source is already bounded. Disabled diagnostics expose no retained data.
    let records = source
        .requests
        .iter()
        .take(source.limit)
        .filter(|_| source.diagnostics_enabled);
    let mut retained_requests = 0;
    for record in records {
        retained_requests += 1;
        let (cohort, index) = match record.is_subagent {
            Some(false) => (&mut cohorts.main, 0),
            Some(true) => (&mut cohorts.sub_agent, 1),
            None => (&mut cohorts.unknown, 2),
        };
        add_observed(&mut cohort.requests, Some(1));
        add_observed(
            &mut cohort.attempted_requests,
            record.upstream_attempts.map(|value| u64::from(value > 0)),
        );
        add_observed(&mut cohort.upstream_attempts, record.upstream_attempts);
        add_observed(&mut cohort.replay_bytes, record.replay_bytes);
        add_observed(&mut cohort.upstream_successes, record.upstream_successes);
        add_observed(&mut cohort.upstream_responses, record.upstream_responses);
        add_observed(&mut cohort.upstream429s, record.upstream_429s);
        add_observed(&mut cohort.capacity_events, record.capacity_events);
        add_observed(
            &mut cohort.admission_reacquisitions,
            record.admission_reacquisitions,
        );
        if let Some(wait) = record.queue_wait_ms {
            add_observed(&mut cohort.admission_observed_requests, Some(1));
            waits[index].push(wait);
        }
        add_observed(
            &mut cohort.admission_acquisitions,
            record.admission_acquisitions,
        );
        if record.is_subagent == Some(true) {
            observe_runtime_context(&mut context, record);
        }
    }
    for (cohort, mut values) in [
        &mut cohorts.main,
        &mut cohorts.sub_agent,
        &mut cohorts.unknown,
    ]
    .into_iter()
    .zip(waits)
    {
        values.sort_unstable();
        if !values.is_empty() {
            cohort.queue_wait_p95_ms = Some(values[(values.len() * 95).div_ceil(100) - 1]);
        }
    }
    (
        RuntimeSnapshot {
            captured_at: DateTime::from_timestamp_millis(source.captured_at_ms)
                .unwrap_or_else(Utc::now),
            started_at: DateTime::from_timestamp_millis(source.started_at_ms)
                .unwrap_or_else(Utc::now),
            retained_requests,
            limit: source.limit,
            sample_capped: source.sample_capped
                || source.retained_requests > source.limit
                || source.requests.len() > source.limit,
            diagnostics_enabled: source.diagnostics_enabled,
            cohorts,
        },
        context,
    )
}

fn observe_runtime_context(context: &mut ContextIntegrity, record: &RequestRuntimeTelemetry) {
    context.marked_children += 1;
    if let Some(scope) = record.history_scope {
        add_observed(&mut context.scope_observed_requests, Some(1));
        add_observed(
            &mut context.own_thread_requests,
            Some(u64::from(scope == HistoryScopeObservation::OwnThread)),
        );
        add_observed(
            &mut context.legacy_scope_requests,
            Some(u64::from(scope == HistoryScopeObservation::Legacy)),
        );
        add_observed(
            &mut context.missing_or_ambiguous_requests,
            Some(u64::from(
                scope == HistoryScopeObservation::MissingOrAmbiguous,
            )),
        );
    }
    if record.history_restored_items.is_some() || record.history_enriched_items.is_some() {
        add_observed(&mut context.history_observed_requests, Some(1));
    }
    add_observed(&mut context.restored_items, record.history_restored_items);
    add_observed(&mut context.enriched_items, record.history_enriched_items);
    if record.exact_duplicates_dropped.is_some() {
        add_observed(&mut context.duplicate_observed_requests, Some(1));
    }
    add_observed(
        &mut context.exact_duplicates_dropped,
        record.exact_duplicates_dropped,
    );
    if let Some(forwarded) = record.task_forwarded {
        add_observed(&mut context.task_observed_requests, Some(1));
        add_observed(&mut context.tasks_forwarded, Some(u64::from(forwarded)));
    }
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
    local_queue: usize,
    capacity_errors: usize,
    server_errors: usize,
    latency_p95_ms: Option<i64>,
    first_token_p95_ms: Option<i64>,
    cohorts: AgentCohorts<RequestHealthCohort>,
    recent_failures: Vec<LoggedFailure>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LoggedFailure {
    request_id: Option<String>,
    session_id: Option<String>,
    session_title: Option<String>,
    provider_id: Option<String>,
    provider_name: Option<String>,
    model: Option<String>,
    request_model: Option<String>,
    category: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_source: Option<FailureSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upstream_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
    error: Option<String>,
    app_type: String,
    at: DateTime<Utc>,
    status_code: i64,
    recorded_error: bool,
    streaming: bool,
    latency_ms: i64,
    first_token_ms: Option<i64>,
    duration_ms: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

pub(crate) fn snapshot_with_admission(
    db: &Database,
    throughput_minutes: Option<u16>,
    admission: Option<CodexAdmissionSnapshot>,
    agent_scope: RequestHealthAgentScope,
) -> Result<RequestHealthOverview, String> {
    let throughput_minutes = throughput_minutes.unwrap_or(1);
    if !matches!(throughput_minutes, 1 | 60) {
        return Err("Throughput window must be 1 or 60 minutes".into());
    }
    let captured_at = Utc::now();
    let conn = db
        .conn
        .lock()
        .map_err(|_| "Request-health database lock is poisoned".to_string())?;
    let now = captured_at.timestamp();
    let mut request_log = read_request_log(&conn, now)
        .map_err(|error| format!("Request-health request-log read failed: {error}"))?;
    let throughput = Some(
        throughput::snapshot_for_scope(&conn, now, throughput_minutes, agent_scope)
            .map_err(|error| format!("Request-health throughput read failed: {error}"))?,
    );
    if let Some(metrics) = &mut request_log.metrics {
        let mut failures = metrics
            .recent_failures
            .iter_mut()
            .filter(|failure| failure.app_type == "codex" && failure.session_id.is_some())
            .peekable();
        if failures.peek().is_some() {
            let titles = session_titles();
            for failure in failures {
                failure.session_title = failure
                    .session_id
                    .as_ref()
                    .and_then(|id| titles.get(id))
                    .map(|title| redact(title, 80));
            }
        }
    }
    let (runtime, context_integrity) = project_runtime(runtime::snapshot());
    Ok(RequestHealthOverview {
        captured_at,
        request_log,
        throughput,
        context_integrity,
        retries: runtime.diagnostics_enabled.then(retries::snapshot),
        runtime,
        lifecycle: cockpit_lifecycle_snapshot(),
        admission,
    })
}

fn read_request_log(conn: &Connection, now: i64) -> rusqlite::Result<RequestLogSnapshot> {
    // Read the saved standard-proxy setting without initializing or changing it.
    let logging_enabled = conn
        .query_row(
            "SELECT enable_logging FROM proxy_config WHERE app_type = 'claude'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .ok();
    Ok(RequestLogSnapshot {
        logging_enabled,
        metrics: Some(request_log_metrics(conn, now)?),
    })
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
        local_queue: 0,
        capacity_errors: 0,
        server_errors: 0,
        latency_p95_ms: None,
        first_token_p95_ms: None,
        cohorts: AgentCohorts::default(),
        recent_failures: Vec::new(),
    };
    let mut latencies = Vec::new();
    let mut first_tokens = Vec::new();
    let mut cohorts = AgentCohorts::<CohortAccumulator>::default();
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
        let raw_error: Option<String> = row.get(3)?;
        let has_error = raw_error
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty());
        let latency_ms: i64 = row.get(4)?;
        let first_token_ms = row.get::<_, Option<i64>>(5)?.filter(|ms| *ms >= 0);
        let failed = !(200..300).contains(&status_code) || has_error;
        let failure_code = if failed {
            row.get_ref(18)?.as_str().ok().and_then(FailureCode::parse)
        } else {
            None
        };
        let category = failure_code.map(FailureCode::category);
        let local_queue = category == Some("local_queue");
        let outcome = RequestOutcome {
            failed,
            local_queue,
            rate_limited: status_code == 429 && !local_queue,
            capacity_error: category == Some("capacity"),
        };
        metrics.logged += 1;
        if latency_ms >= 0 {
            latencies.push(latency_ms);
        }
        first_tokens.extend(first_token_ms);

        if row.get_ref(8)?.as_str().ok() == Some("codex") {
            let is_subagent = logged_codex_agent_role(row.get_ref(21)?.as_str().ok());
            cohorts
                .for_role_mut(is_subagent)
                .observe(outcome, latency_ms, first_token_ms);
        }
        if !outcome.failed {
            metrics.usage_unavailable += usize::from(row.get::<_, bool>(9)?);
            continue;
        }

        metrics.failed += 1;
        metrics.local_queue += usize::from(outcome.local_queue);
        metrics.capacity_errors += usize::from(outcome.capacity_error);
        metrics.rate_limited += usize::from(outcome.rate_limited);
        metrics.server_errors += usize::from((500..600).contains(&status_code));
        if metrics.recent_failures.len() < RECENT_FAILURE_LIMIT {
            if let Some(at) = DateTime::from_timestamp(created_at, 0) {
                // Validate stored identifiers and display labels before IPC.
                let request_id = Uuid::try_parse(row.get_ref(7)?.as_str().unwrap_or_default())
                    .ok()
                    .map(|id| id.to_string());
                let session_id = row
                    .get_ref(10)?
                    .as_str()
                    .ok()
                    .and_then(|id| safe_label(id, true));
                let error = raw_error
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| redact(value, 180));
                let app_type = row.get_ref(8)?.as_str().unwrap_or_default();
                let app_type = (app_type.len() <= 32)
                    .then(|| app_type.parse::<AppType>().ok())
                    .flatten();
                let provider_id = row
                    .get_ref(11)?
                    .as_str()
                    .ok()
                    .and_then(|id| safe_label(id, true));
                let provider_name = provider_id
                    .as_deref()
                    .zip(app_type.as_ref())
                    .and_then(|(id, app)| provider_display_name(conn, id, app).ok().flatten());
                let model = row
                    .get_ref(12)?
                    .as_str()
                    .ok()
                    .and_then(|model| safe_label(model, true));
                let request_model = row
                    .get_ref(13)?
                    .as_str()
                    .ok()
                    .and_then(|model| safe_label(model, true));
                let duration_ms = row.get::<_, Option<i64>>(14)?.filter(|value| *value >= 0);
                let input_tokens = row.get::<_, Option<i64>>(15)?.filter(|value| *value >= 0);
                let output_tokens = row.get::<_, Option<i64>>(16)?.filter(|value| *value >= 0);
                let failure_source = row
                    .get_ref(17)?
                    .as_str()
                    .ok()
                    .and_then(FailureSource::parse);
                let failure_code = failure_code.or_else(|| {
                    failure_source
                        .is_none()
                        .then(|| legacy_sse_code(raw_error.as_deref()?))
                        .flatten()
                });
                let upstream_status = row
                    .get_ref(19)?
                    .as_i64()
                    .ok()
                    .filter(|status| (100..=599).contains(status))
                    .map(|status| status as u16);
                let trace_id = row
                    .get_ref(20)?
                    .as_str()
                    .ok()
                    .and_then(|id| Uuid::try_parse(id).ok())
                    .map(|id| id.to_string());
                let usage_unavailable: bool = row.get(9)?;
                let category = failure_code.map_or_else(
                    || match failure_source {
                        Some(FailureSource::Transport) => "transport".into(),
                        Some(FailureSource::UpstreamSse) => "upstream".into(),
                        _ => failure_category(
                            upstream_status.map_or(status_code, i64::from),
                            raw_error.as_deref(),
                            first_token_ms.filter(|ms| *ms >= 0),
                            latency_ms,
                            usage_unavailable,
                        ),
                    },
                    |code| code.category().into(),
                );
                metrics.recent_failures.push(LoggedFailure {
                    at,
                    request_id,
                    session_id,
                    session_title: None,
                    provider_id,
                    provider_name,
                    model,
                    request_model,
                    category,
                    failure_source,
                    failure_code: failure_code.map(FailureCode::as_str),
                    upstream_status,
                    trace_id,
                    error,
                    app_type: app_type.map_or("unknown".into(), |app| app.as_str().into()),
                    status_code,
                    recorded_error: has_error,
                    streaming: row.get(6)?,
                    latency_ms,
                    first_token_ms: first_token_ms.filter(|ms| *ms >= 0),
                    duration_ms,
                    input_tokens,
                    output_tokens,
                });
            }
        }
    }
    metrics.sample_capped = rows.next()?.is_some();
    metrics.latency_p95_ms = p95(&mut latencies);
    metrics.first_token_p95_ms = p95(&mut first_tokens);
    metrics.cohorts = AgentCohorts {
        main: cohorts.main.finish(),
        sub_agent: cohorts.sub_agent.finish(),
        unknown: cohorts.unknown.finish(),
    };
    Ok(metrics)
}

#[derive(Clone, Copy)]
struct RequestOutcome {
    failed: bool,
    rate_limited: bool,
    local_queue: bool,
    capacity_error: bool,
}

#[derive(Debug, Default)]
struct CohortAccumulator {
    metrics: RequestHealthCohort,
    latencies: Vec<i64>,
    first_tokens: Vec<i64>,
}

impl CohortAccumulator {
    fn observe(&mut self, outcome: RequestOutcome, latency_ms: i64, first_token_ms: Option<i64>) {
        self.metrics.request_count += 1;
        self.metrics.successful_requests += usize::from(!outcome.failed);
        self.metrics.failed_requests += usize::from(outcome.failed);
        self.metrics.rate_limited += usize::from(outcome.rate_limited);
        self.metrics.local_queue += usize::from(outcome.local_queue);
        self.metrics.capacity_errors += usize::from(outcome.capacity_error);
        if latency_ms >= 0 {
            self.latencies.push(latency_ms);
        }
        self.first_tokens.extend(first_token_ms);
    }

    fn finish(mut self) -> RequestHealthCohort {
        self.metrics.latency_p95_ms = p95(&mut self.latencies);
        self.metrics.first_token_p95_ms = p95(&mut self.first_tokens);
        self.metrics
    }
}

fn legacy_sse_code(error: &str) -> Option<FailureCode> {
    let (event, rest) = error.strip_prefix("SSE ")?.split_once(": ")?;
    if !super::super::response_processor::is_codex_sse_failure_event(event) {
        return None;
    }
    let (code, summary) = rest.split_once("; ")?;
    if !summary.starts_with("HTTP success does not imply stream success;") {
        return None;
    }
    FailureCode::parse(code)
}

fn failure_category(
    status_code: i64,
    error: Option<&str>,
    first_token_ms: Option<i64>,
    latency_ms: i64,
    usage_unavailable: bool,
) -> String {
    let text = error.unwrap_or_default().to_ascii_lowercase();
    if status_code == 429
        || text.contains("rate limit")
        || text.contains("quota")
        || text.contains("usage limit")
    {
        return "rate_limit".into();
    }
    if status_code == 401
        || status_code == 403
        || text.contains("unauthorized")
        || text.contains("api key")
        || text.contains("authentication")
    {
        return "auth".into();
    }
    if status_code == 404
        || text.contains("not supported")
        || text.contains("unknown model")
        || text.contains("model not found")
    {
        return "model".into();
    }
    if text.contains("timeout")
        || text.contains("timed out")
        || (first_token_ms.is_none() && latency_ms >= 600_000)
    {
        return "timeout".into();
    }
    if text.starts_with("sse ") && text.contains("http success does not imply stream success;") {
        return "upstream".into();
    }
    if text
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "stream"
                    | "streaming"
                    | "sse"
                    | "decode"
                    | "decoding"
                    | "eof"
                    | "disconnect"
                    | "disconnected"
            )
        })
    {
        return "stream".into();
    }
    if (500..600).contains(&status_code) {
        return "upstream".into();
    }
    if usage_unavailable {
        return "usage_unavailable".into();
    }
    "other".into()
}

const SESSION_INDEX_MAX_BYTES: u64 = 512 * 1024;
const SESSION_INDEX_MAX_LINES: usize = 4000;

fn session_titles_newest_first<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    for line in lines.take(SESSION_INDEX_MAX_LINES) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(id), Some(title)) = (
            value.get("id").and_then(serde_json::Value::as_str),
            value.get("thread_name").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let (id, title) = (id.trim(), title.trim());
        if !id.is_empty() && !title.is_empty() && !title.chars().any(char::is_control) {
            titles
                .entry(id.to_owned())
                .or_insert_with(|| title.to_owned());
        }
    }
    titles
}

fn read_session_index(mut file: impl Read + Seek) -> io::Result<HashMap<String, String>> {
    let end = file.seek(SeekFrom::End(0))?;
    let start = end.saturating_sub(SESSION_INDEX_MAX_BYTES);
    // Include one byte before the window so a first line at the boundary is
    // kept only when the preceding byte is a newline.
    let offset = start.saturating_sub(1);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(end - offset).read_to_end(&mut bytes)?;
    let complete = if start == 0 {
        &bytes[..]
    } else {
        bytes
            .splitn(2, |byte| *byte == b'\n')
            .nth(1)
            .unwrap_or_default()
    };
    Ok(session_titles_newest_first(
        String::from_utf8_lossy(complete).lines().rev(),
    ))
}

fn session_titles() -> HashMap<String, String> {
    let path = crate::codex_config::get_codex_config_dir().join("session_index.jsonl");
    File::open(path)
        .and_then(read_session_index)
        .unwrap_or_default()
}

fn p95(samples: &mut [i64]) -> Option<i64> {
    let index = (samples.len() * 95).div_ceil(100).checked_sub(1)?;
    Some(*samples.select_nth_unstable(index).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_source(requests: Vec<RequestRuntimeTelemetry>) -> runtime::RequestRuntimeSnapshot {
        runtime::RequestRuntimeSnapshot {
            started_at_ms: 1_700_000_000_000,
            captured_at_ms: 1_700_000_001_000,
            retained_requests: requests.len(),
            limit: 512,
            sample_capped: false,
            diagnostics_enabled: true,
            requests,
        }
    }

    #[test]
    fn runtime_projection_preserves_observed_zero_and_unavailable_counters() {
        let source = runtime_source(vec![
            RequestRuntimeTelemetry {
                is_subagent: Some(true),
                upstream_attempts: Some(2),
                replay_bytes: Some(120),
                upstream_successes: Some(1),
                upstream_429s: Some(0),
                queue_wait_ms: Some(0),
                admission_acquisitions: Some(1),
                admission_reacquisitions: Some(0),
                history_scope: Some(HistoryScopeObservation::OwnThread),
                history_restored_items: Some(0),
                history_enriched_items: Some(3),
                exact_duplicates_dropped: Some(0),
                task_forwarded: Some(false),
                ..Default::default()
            },
            RequestRuntimeTelemetry {
                is_subagent: Some(true),
                ..Default::default()
            },
            RequestRuntimeTelemetry::default(),
        ]);
        let (snapshot, context) = project_runtime(source);
        assert_eq!(snapshot.retained_requests, 3);
        assert_eq!(snapshot.cohorts.main.requests, Some(0));
        assert_eq!(snapshot.cohorts.sub_agent.requests, Some(2));
        assert_eq!(snapshot.cohorts.unknown.requests, Some(1));
        let cohort = &snapshot.cohorts.sub_agent;
        assert_eq!(cohort.attempted_requests, Some(1));
        assert_eq!(cohort.upstream_attempts, Some(2));
        assert_eq!(cohort.replay_bytes, Some(120));
        assert_eq!(cohort.upstream_successes, Some(1));
        assert_eq!(cohort.upstream429s, Some(0));
        assert_eq!(cohort.capacity_events, None);
        assert_eq!(cohort.admission_observed_requests, Some(1));
        assert_eq!(cohort.queue_wait_p95_ms, Some(0));
        assert_eq!(cohort.admission_acquisitions, Some(1));
        assert_eq!(cohort.admission_reacquisitions, Some(0));
        assert_eq!(context.marked_children, 2);
        assert_eq!(context.scope_observed_requests, Some(1));
        assert_eq!(context.own_thread_requests, Some(1));
        assert_eq!(context.legacy_scope_requests, Some(0));
        assert_eq!(context.missing_or_ambiguous_requests, Some(0));
        assert_eq!(context.history_observed_requests, Some(1));
        assert_eq!(context.restored_items, Some(0));
        assert_eq!(context.enriched_items, Some(3));
        assert_eq!(context.duplicate_observed_requests, Some(1));
        assert_eq!(context.exact_duplicates_dropped, Some(0));
        assert_eq!(context.task_observed_requests, Some(1));
        assert_eq!(context.tasks_forwarded, Some(0));
        let json = serde_json::to_value(snapshot).unwrap();
        assert_eq!(json["cohorts"]["subAgent"]["upstream429s"], 0);
        assert!(json["cohorts"]["subAgent"]["capacityEvents"].is_null());
        assert!(json["cohorts"]["unknown"]["upstreamAttempts"].is_null());
    }

    #[test]
    fn runtime_projection_bounds_coverage_and_ignores_disabled_records() {
        let records = (0..40)
            .map(|wait| RequestRuntimeTelemetry {
                is_subagent: Some(false),
                queue_wait_ms: Some(wait),
                ..Default::default()
            })
            .collect();
        let mut source = runtime_source(records);
        source.limit = 20;
        let (snapshot, context) = project_runtime(source.clone());
        assert_eq!(snapshot.retained_requests, 20);
        assert!(snapshot.sample_capped);
        assert_eq!(snapshot.cohorts.main.requests, Some(20));
        assert_eq!(snapshot.cohorts.main.admission_observed_requests, Some(20));
        assert_eq!(snapshot.cohorts.main.queue_wait_p95_ms, Some(18));
        assert_eq!(context.marked_children, 0);
        assert_eq!(context.scope_observed_requests, None);
        source.diagnostics_enabled = false;
        let (snapshot, context) = project_runtime(source);
        assert_eq!(snapshot.retained_requests, 0);
        assert_eq!(snapshot.cohorts.main.requests, None);
        assert_eq!(snapshot.cohorts.main.queue_wait_p95_ms, None);
        assert_eq!(snapshot.cohorts.main.upstream_attempts, None);
        assert_eq!(context.history_observed_requests, None);
    }

    #[test]
    fn runtime_context_serializes_only_observed_scope_evidence() {
        let source = runtime_source(vec![RequestRuntimeTelemetry {
            is_subagent: Some(true),
            history_scope: Some(HistoryScopeObservation::MissingOrAmbiguous),
            ..Default::default()
        }]);
        let (_, context) = project_runtime(source);
        let json = serde_json::to_value(context).unwrap();
        assert_eq!(json["markedChildren"], 1);
        assert_eq!(json["missingOrAmbiguousRequests"], 1);
        assert!(json["restoredItems"].is_null());
        assert!(json.get("semanticsCounts").is_none());
    }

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
                Some("Bearer secret-token fixture-private-error"),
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

        let snapshot = read_request_log(&conn, NOW).unwrap();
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
        assert!(!failures.to_string().contains("secret-token"));
        assert!(failures[1]["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("[redacted]"));
    }

    #[test]
    fn recent_failure_labels_are_safe_and_provider_names_are_app_scoped() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for (id, app, name) in [
            ("shared", "claude", "Z Claude"),
            ("shared", "codex", "A Codex"),
            ("private-name", "codex", "Bearer fixture-hidden"),
        ] {
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config)
                 VALUES (?1, ?2, ?3, '{}')",
                params![id, app, name],
            )
            .unwrap();
        }
        let oversized_model = "x".repeat(129);
        for (id, app, provider, session, model, request_model) in [
            (
                "normal",
                "codex",
                "shared",
                "safe-session",
                "vendor/model:stable",
                "model",
            ),
            (
                "name",
                "codex",
                "private-name",
                "sk-fixture-hidden",
                "sk-fixture-hidden",
                &oversized_model,
            ),
            (
                "ids",
                "codex",
                "sk-fixture-hidden",
                "id\nbreak",
                "other",
                "https://fixture.invalid/model",
            ),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, app_type, provider_id,
                    session_id, model, request_model, created_at, status_code, latency_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 502, 50)",
                params![id, app, provider, session, model, request_model, NOW],
            )
            .unwrap();
        }

        let rows = request_log_metrics(&conn, NOW).unwrap().recent_failures;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].provider_name.as_deref(), Some("A Codex"));
        assert_eq!(rows[2].session_id.as_deref(), Some("safe-session"));
        assert_eq!(rows[2].model.as_deref(), Some("vendor/model:stable"));
        assert_eq!(rows[1].provider_id.as_deref(), Some("private-name"));
        assert!(rows[1].provider_name.is_none());
        assert!(rows[1].session_id.is_none());
        assert!(rows[1].model.is_none());
        assert!(rows[1].request_model.is_none());
        assert!(rows[0].provider_id.is_none());
        assert!(rows[0].session_id.is_none());
        assert!(rows[0].request_model.is_none());
        assert!(!serde_json::to_string(&rows)
            .unwrap()
            .contains("fixture-hidden"));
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
    fn failure_categories_distinguish_actionable_causes() {
        assert_eq!(failure_category(429, None, None, 100, false), "rate_limit");
        assert_eq!(
            failure_category(200, Some("Unauthorized api key"), None, 100, false),
            "auth"
        );
        assert_eq!(
            failure_category(404, Some("model not supported"), None, 100, false),
            "model"
        );
        assert_eq!(failure_category(200, None, None, 700_000, false), "timeout");
        assert_eq!(
            failure_category(200, Some("stream decode failed"), Some(1), 100, false),
            "stream"
        );
        assert_eq!(failure_category(502, None, Some(1), 100, false), "upstream");
        assert_eq!(
            failure_category(502, Some("upstream server error"), Some(1), 100, false),
            "upstream"
        );
        assert_eq!(
            failure_category(200, None, Some(1), 100, true),
            "usage_unavailable"
        );
        assert_eq!(failure_category(200, None, Some(1), 100, false), "other");
    }

    #[test]
    fn local_queue_exhaustion_is_separate_from_provider_rate_limits() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for (source, code) in [
            ("upstream_http", "rate_limit_exceeded"),
            ("proxy", "cc_switch_admission_queue_timeout"),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                    latency_ms, status_code, created_at, failure_source, failure_code)
                 VALUES (?1, 'fixture', 'codex', 'model', 10, 429, ?2, ?1, ?3)",
                params![source, NOW, code],
            )
            .unwrap();
        }
        let metrics = request_log_metrics(&conn, NOW).unwrap();
        assert_eq!(metrics.failed, 2);
        assert_eq!(metrics.rate_limited, 1);
        assert_eq!(metrics.local_queue, 1);
        assert_eq!(metrics.recent_failures[0].category, "local_queue");
        assert_eq!(metrics.recent_failures[1].category, "rate_limit");
    }

    #[test]
    fn overview_projects_live_admission_pressure_and_omits_it_when_inactive() {
        let db = Database::memory().unwrap();
        let overview = snapshot_with_admission(
            &db,
            Some(1),
            Some(CodexAdmissionSnapshot {
                routes: 1,
                active: 2,
                effective_limit: 2,
                ceiling: 4,
                waiting: 5,
                oldest_wait_ms: Some(185_000),
                wait_budget_ms: 240_000,
                near_timeout: true,
                cooling_routes: 1,
                max_cooldown_remaining_ms: Some(42_000),
                probe_ups: 2,
                capacity_downgrades: 1,
            }),
            RequestHealthAgentScope::All,
        )
        .unwrap();
        let value = serde_json::to_value(overview).unwrap();
        assert_eq!(value["admission"]["routes"], 1);
        assert_eq!(value["admission"]["active"], 2);
        assert_eq!(value["admission"]["effectiveLimit"], 2);
        assert_eq!(value["admission"]["ceiling"], 4);
        assert_eq!(value["admission"]["waiting"], 5);
        assert_eq!(value["admission"]["oldestWaitMs"], 185_000);
        assert_eq!(value["admission"]["waitBudgetMs"], 240_000);
        assert_eq!(value["admission"]["nearTimeout"], true);
        assert_eq!(value["admission"]["coolingRoutes"], 1);
        assert_eq!(value["admission"]["maxCooldownRemainingMs"], 42_000);
        assert_eq!(value["admission"]["probeUps"], 2);
        assert_eq!(value["admission"]["capacityDowngrades"], 1);

        let without =
            snapshot_with_admission(&db, Some(1), None, RequestHealthAgentScope::All).unwrap();
        let value = serde_json::to_value(without).unwrap();
        assert!(value.get("admission").is_none());
    }

    #[test]
    fn provider_capacity_pressure_is_counted_separately_from_generic_errors() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for (index, (source, code, status)) in [
            ("upstream_sse", Some("gateway_concurrency_limit"), 502),
            ("upstream_sse", Some("gateway_queue_full"), 502),
            ("upstream_sse", Some("overloaded_error"), 502),
            ("upstream_http", Some("rate_limit_exceeded"), 429),
            ("proxy", Some("cc_switch_admission_queue_timeout"), 429),
            ("upstream_http", None, 503),
        ]
        .into_iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                    latency_ms, status_code, created_at, failure_source, failure_code)
                 VALUES (?1, 'fixture', 'codex', 'model', 10, ?2, ?3, ?4, ?5)",
                params![format!("fixture-{index}"), status, NOW, source, code],
            )
            .unwrap();
        }
        let metrics = request_log_metrics(&conn, NOW).unwrap();
        assert_eq!(metrics.failed, 6);
        assert_eq!(metrics.capacity_errors, 3);
        assert_eq!(metrics.rate_limited, 1);
        assert_eq!(metrics.local_queue, 1);
        assert_eq!(metrics.server_errors, 4);
    }

    #[test]
    fn overview_projects_validated_failure_provenance_and_reads_legacy_summaries() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        let trace = Uuid::new_v4().to_string();
        for (id, source, code, status, trace_id, summary) in [
            (
                "provider-response-id", Some("upstream_sse"), Some("gateway_concurrency_limit"),
                Some(200), Some(trace.as_str()), "stream transport failure",
            ),
            (
                "legacy", None, None, None, None,
                "SSE response.failed: service_unavailable_error; HTTP success does not imply stream success; see codex-router.log / scoped error capture",
            ),
            (
                "malformed", Some("external-source"), Some("private-code"),
                Some(-1), Some("external-request-id"), "upstream server error",
            ),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                    latency_ms, status_code, error_message, created_at, failure_source, failure_code,
                    upstream_status, request_health_trace)
                 VALUES (?1, 'provider', 'codex', 'model', 10, 502, ?7, ?2, ?3, ?4, ?5, ?6)",
                params![id, NOW, source, code, status, trace_id, summary],
            )
            .unwrap();
        }
        let metrics = request_log_metrics(&conn, NOW).unwrap();
        let failures = serde_json::to_value(metrics.recent_failures).unwrap();
        assert_eq!(failures[2]["category"], "capacity");
        assert_eq!(failures[2]["failureSource"], "upstream_sse");
        assert_eq!(failures[2]["failureCode"], "gateway_concurrency_limit");
        assert_eq!(failures[2]["upstreamStatus"], 200);
        assert_eq!(failures[2]["statusCode"], 502);
        assert_eq!(failures[2]["traceId"], trace);
        assert!(failures[2]["requestId"].is_null());
        assert_eq!(failures[1]["category"], "upstream");
        assert_eq!(failures[1]["failureCode"], "service_unavailable_error");
        assert!(failures[1].get("failureSource").is_none());
        assert!(failures[1].get("upstreamStatus").is_none());
        assert!(failures[1].get("traceId").is_none());
        assert_eq!(failures[0]["category"], "upstream");
        assert!(!failures.to_string().contains("external-request-id"));
        assert!(!failures.to_string().contains("private-code"));
        assert!(!failures.to_string().contains("external-source"));
    }

    #[test]
    fn session_index_titles_are_bounded_and_ignore_malformed_rows() {
        let lines = [
            r#"{"id":"s1","thread_name":"Refork routing"}"#,
            "not json",
            r#"{"id":"s2"}"#,
            r#"{"id":"s3","thread_name":"   "}"#,
            r#"{"id":"s4","thread_name":"Sublyx search"}"#,
        ];
        let titles = session_titles_newest_first(lines.iter().rev().copied());
        assert_eq!(titles.get("s1").map(String::as_str), Some("Refork routing"));
        assert_eq!(titles.get("s4").map(String::as_str), Some("Sublyx search"));
        assert_eq!(titles.len(), 2);
    }

    #[test]
    fn session_index_keeps_latest_rename_when_the_front_is_outside_the_read_budget() {
        let retained = concat!(
            "{\"id\":\"partial\",\"thread_name\":\"not a complete line\"}\n",
            "{\"id\":\"renamed\",\"thread_name\":\"old title\"}\n",
            "{\"id\":\"renamed\",\"thread_name\":\"current title\"}\n",
            "{\"id\":\"recent\",\"thread_name\":\"最近のセッション\"}\n",
            "{\"id\":\"unfinished\",\"thread_name\":",
        );
        let mut file = b"{\"id\":\"old\",\"thread_name\":\"out of window\"}\n".to_vec();
        file.resize(2 * SESSION_INDEX_MAX_BYTES as usize - retained.len(), b'x');
        file.extend_from_slice(retained.as_bytes());
        let titles = read_session_index(std::io::Cursor::new(file)).unwrap();
        assert_eq!(titles.len(), 2);
        assert_eq!(titles["renamed"], "current title");
        assert_eq!(titles["recent"], "最近のセッション");
    }

    #[test]
    fn session_index_applies_line_limit_from_the_end() {
        let mut file = b"{\"id\":\"old\",\"thread_name\":\"old title\"}\n".to_vec();
        for _ in 0..SESSION_INDEX_MAX_LINES {
            file.extend_from_slice(b"invalid\n");
        }
        file.extend_from_slice(b"{\"id\":\"recent\",\"thread_name\":\"current title\"}\n");
        let titles = read_session_index(std::io::Cursor::new(file)).unwrap();
        assert_eq!(titles.len(), 1);
        assert_eq!(titles["recent"], "current title");
    }

    #[test]
    fn overview_distinguishes_empty_logs_from_an_unavailable_source() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        let metrics = read_request_log(&conn, NOW).unwrap().metrics.unwrap();
        assert_eq!(metrics.logged, 0);
        assert_eq!(metrics.latency_p95_ms, None);
        conn.execute("DROP TABLE proxy_request_logs", []).unwrap();
        assert!(read_request_log(&conn, NOW).is_err());
    }

    #[test]
    fn overview_uses_request_bound_roles_for_the_same_logged_outcomes() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "INSERT INTO codex_usage_sessions (session_id, file_path, last_seen_at)
                VALUES ('shared', 'fixture.jsonl', 1);",
        )
        .unwrap();
        for (id, status, code, telemetry, source, app) in [
            (
                "main",
                200,
                None,
                Some(r#"{"isSubagent":false}"#),
                "proxy",
                "codex",
            ),
            ("legacy", 200, None, None, "proxy", "codex"),
            (
                "malformed",
                200,
                None,
                Some(r#"{"isSubagent":"true"}"#),
                "proxy",
                "codex",
            ),
            (
                "limited",
                429,
                None,
                Some(r#"{"isSubagent":true}"#),
                "proxy",
                "codex",
            ),
            (
                "queue",
                429,
                Some("cc_switch_admission_queue_timeout"),
                Some(r#"{"is_subagent":true}"#),
                "proxy",
                "codex",
            ),
            (
                "capacity",
                502,
                Some("gateway_queue_full"),
                Some(r#"{"isSubagent":true}"#),
                "proxy",
                "codex",
            ),
            (
                "import",
                200,
                None,
                Some(r#"{"isSubagent":true}"#),
                "codex_session",
                "codex",
            ),
            (
                "other-app",
                200,
                None,
                Some(r#"{"isSubagent":true}"#),
                "proxy",
                "claude",
            ),
        ] {
            conn.execute(
                "INSERT INTO proxy_request_logs
                    (request_id, provider_id, app_type, model, session_id, latency_ms,
                    first_token_ms, status_code, created_at, failure_code, codex_effort_telemetry, data_source)
                 VALUES (?1, 'provider', ?2, 'model', 'shared', 100, 20, ?3, ?4, ?5, ?6, ?7)",
                params![id, app, status, NOW, code, telemetry, source],
            ).unwrap();
        }
        let metrics = request_log_metrics(&conn, NOW).unwrap();
        assert_eq!(metrics.logged, 7);
        assert_eq!(metrics.rate_limited, 1);
        assert_eq!(metrics.local_queue, 1);
        assert_eq!(metrics.capacity_errors, 1);
        let cohorts = metrics.cohorts;
        assert_eq!(cohorts.main.successful_requests, 1);
        assert_eq!(cohorts.unknown.successful_requests, 2);
        assert_eq!(cohorts.sub_agent.request_count, 3);
        assert_eq!(cohorts.sub_agent.failed_requests, 3);
        assert_eq!(cohorts.sub_agent.rate_limited, metrics.rate_limited);
        assert_eq!(cohorts.sub_agent.local_queue, metrics.local_queue);
        assert_eq!(cohorts.sub_agent.capacity_errors, metrics.capacity_errors);
        assert_eq!(cohorts.sub_agent.latency_p95_ms, Some(100));
    }
}
