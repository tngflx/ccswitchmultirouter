//! Output-rate estimates from the durable proxy request log.

use super::{logged_codex_agent_role, provider_display_name, safe_label, RequestHealthAgentScope};
use crate::app_config::AppType;
use crate::provider::{Provider, ProviderMeta};
use crate::services::sql_helpers::fresh_input_sql;
use rusqlite::{params, Connection, OptionalExtension, Statement};
use serde::Serialize;
use std::collections::HashMap;
use std::ops::AddAssign;

const BASELINE_HOURS: i64 = 24;
const WEEK_DAYS: usize = 7;
const WEEK_HOURS: i64 = BASELINE_HOURS * WEEK_DAYS as i64;
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3600;
const SCAN_LIMIT: usize = 4096;
const MAX_COHORTS: usize = 6;
const MAX_ROUTING_KEY_BYTES: usize = 256;
const MINIMUM_SAMPLES: usize = 10;
const SLOWDOWN_THRESHOLD_PERCENT: u32 = 25;
const MINIMUM_OUTPUT_TOKENS: i64 = 8;
const MINIMUM_OUTPUT_DURATION_MS: i64 = 100;

/// Decode window used by token/sec estimates.
///
/// `first_event_ms` and `latency_ms` share the request-start origin. When the
/// first content timing is available, subtracting it from latency gives the
/// content-to-end generation window. `measured_ms` is the first-upstream-byte
/// to stream-end window and is only a fallback for rows without first-content
/// timing, since it has a different clock origin.
pub(super) fn decode_window_ms(
    latency_ms: i64,
    first_event_ms: Option<i64>,
    measured_ms: Option<i64>,
) -> Option<i64> {
    if let Some(measured) = measured_ms {
        // An explicitly recorded but invalid window is evidence of a bad row,
        // even when request-relative first-content timing is also present.
        if measured < MINIMUM_OUTPUT_DURATION_MS {
            return None;
        }
    }
    if let Some(first) = first_event_ms {
        if first < 0 {
            return None;
        }
        let generation = latency_ms.saturating_sub(first);
        if generation <= 0 {
            return None;
        }
        return Some(generation);
    }

    // Rows recorded before request-relative first-content timing was added can
    // still use the first-byte-to-end measurement.
    measured_ms.filter(|value| *value > 0)
}

// Filter eligibility after taking the newest indexed rows in each window. A
// burst of imports or failed requests must stay within the same work budget.
// Input percentiles use the same fresh-input normalization as Usage Statistics
// so cache-inclusive protocol rows remain comparable across views.
fn window_sql() -> String {
    format!(
        "SELECT
            COALESCE(l.data_source, 'proxy') = 'proxy'
                AND l.is_streaming = 1 AND l.status_code BETWEEN 200 AND 299
                AND l.usage_unavailable = 0
                AND l.error_message IS NULL,
            l.app_type, l.provider_id, l.model, {}, l.output_tokens, l.latency_ms, l.first_token_ms,
            l.duration_ms, l.status_code, l.error_message,
            l.failure_source, l.failure_code, l.codex_effort_telemetry,
            COALESCE(l.data_source, 'proxy') = 'proxy'
        FROM proxy_request_logs l
        WHERE l.created_at >= ?1 AND l.created_at < ?2
        ORDER BY l.created_at DESC, l.rowid DESC
        LIMIT ?3",
        fresh_input_sql("l")
    )
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThroughputSnapshot {
    current_minutes: u16,
    baseline_hours: i64,
    week_hours: i64,
    scan_limit: usize,
    minimum_samples: usize,
    slowdown_threshold_percent: u32,
    minimum_output_tokens: i64,
    minimum_output_duration_ms: i64,
    coverage: Coverage,
    cohorts: Vec<ThroughputCohort>,
}

#[derive(Debug, Serialize)]
struct Coverage {
    current: WindowCoverage,
    baseline: WindowCoverage,
    week: WindowCoverage,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowCoverage {
    scanned_rows: usize,
    sample_capped: bool,
}

#[derive(Debug, Serialize)]
struct ThroughputCohort {
    scope: Scope,
    current: ThroughputWindow,
    baseline: ThroughputWindow,
    week: ThroughputWindow,
    comparison: Comparison,
    signals: CohortSignals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Scope {
    app_type: AppType,
    provider_id: Option<String>,
    provider_name: Option<String>,
    model: Option<String>,
    open_ai_official: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThroughputWindow {
    sample_count: usize,
    output_tokens_per_second_p50: Option<f64>,
    output_tokens_per_second_max: Option<f64>,
    ttft_p50_ms: Option<f64>,
    ttft_p95_ms: Option<i64>,
    input_tokens_p50: Option<f64>,
}

/// Counts of upstream rejection responses in the same bounded log windows as
/// the speed samples. Only counts cross IPC; raw error messages never do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThroughputSignals {
    rate_limited: usize,
    upstream_unavailable: usize,
    stream_interrupted: usize,
    local_queue: usize,
    protocol_mismatch: usize,
}

impl ThroughputSignals {
    fn is_empty(self) -> bool {
        self == Self::default()
    }
}

impl AddAssign for ThroughputSignals {
    fn add_assign(&mut self, other: Self) {
        self.rate_limited += other.rate_limited;
        self.upstream_unavailable += other.upstream_unavailable;
        self.stream_interrupted += other.stream_interrupted;
        self.local_queue += other.local_queue;
        self.protocol_mismatch += other.protocol_mismatch;
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct CohortSignals {
    current: ThroughputSignals,
    baseline: ThroughputSignals,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Comparison {
    baseline_ratio: Option<f64>,
    week_ratio: Option<f64>,
    slowdown_percent: Option<f64>,
    status: ComparisonStatus,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ComparisonStatus {
    InsufficientData,
    WithinBaseline,
    Slower,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CohortKey {
    app_type: AppType,
    provider_id: String,
    model: String,
}

#[derive(Debug)]
struct Sample {
    output_tokens_per_second: f64,
    ttft_ms: Option<i64>,
    input_tokens: Option<i64>,
}

#[cfg(test)]
fn snapshot(
    conn: &Connection,
    now: i64,
    current_minutes: u16,
) -> rusqlite::Result<ThroughputSnapshot> {
    snapshot_for_scope(conn, now, current_minutes, RequestHealthAgentScope::All)
}

pub(super) fn snapshot_for_scope(
    conn: &Connection,
    now: i64,
    current_minutes: u16,
    agent_scope: RequestHealthAgentScope,
) -> rusqlite::Result<ThroughputSnapshot> {
    let sql = window_sql();
    let mut statement = conn.prepare_cached(&sql)?;
    let current_start = now.saturating_sub(i64::from(current_minutes) * SECONDS_PER_MINUTE);
    let mut current_samples = HashMap::<CohortKey, (usize, Vec<Sample>)>::new();
    let mut current_signals = HashMap::<CohortKey, ThroughputSignals>::new();
    let current = scan_window(
        &mut statement,
        current_start,
        now.saturating_add(1),
        SCAN_LIMIT,
        &mut current_signals,
        agent_scope,
        |key, sample, row_index| {
            current_samples
                .entry(key)
                .or_insert_with(|| (row_index, Vec::new()))
                .1
                .push(sample);
        },
    )?;
    let mut selected_cohorts: Vec<_> = current_samples.into_iter().collect();
    selected_cohorts.sort_unstable_by_key(|(_, (first_row, samples))| {
        (std::cmp::Reverse(samples.len()), *first_row)
    });
    selected_cohorts.truncate(MAX_COHORTS);

    // Each reference ends where the current window begins. A separate row budget
    // for each day of the week preserves older evidence on busy days.
    let mut baseline_signals = HashMap::<CohortKey, ThroughputSignals>::new();
    let (baseline, mut baseline_samples) = scan_baseline(
        &mut statement,
        current_start,
        1,
        &selected_cohorts,
        &mut baseline_signals,
        agent_scope,
    )?;
    // The weekly baseline shares the same row budget; its signals are not shown
    // but must stay in the same bounded pass so no extra history scan is added.
    let mut week_signals = HashMap::<CohortKey, ThroughputSignals>::new();
    let (week, mut week_samples) = scan_baseline(
        &mut statement,
        current_start,
        WEEK_DAYS,
        &selected_cohorts,
        &mut week_signals,
        agent_scope,
    )?;
    let mut cohorts = Vec::with_capacity(selected_cohorts.len());
    for (key, (_, samples)) in selected_cohorts {
        let current = summarize(&samples);
        let baseline = summarize(&baseline_samples.remove(&key).unwrap_or_default());
        let week = summarize(&week_samples.remove(&key).unwrap_or_default());
        let comparison = compare(&current, &baseline, &week);
        let signals = CohortSignals {
            current: current_signals.remove(&key).unwrap_or_default(),
            baseline: baseline_signals.remove(&key).unwrap_or_default(),
        };
        cohorts.push(ThroughputCohort {
            scope: scope(conn, key)?,
            current,
            baseline,
            week,
            comparison,
            signals,
        });
    }
    Ok(ThroughputSnapshot {
        current_minutes,
        baseline_hours: BASELINE_HOURS,
        week_hours: WEEK_HOURS,
        scan_limit: SCAN_LIMIT,
        minimum_samples: MINIMUM_SAMPLES,
        slowdown_threshold_percent: SLOWDOWN_THRESHOLD_PERCENT,
        minimum_output_tokens: MINIMUM_OUTPUT_TOKENS,
        minimum_output_duration_ms: MINIMUM_OUTPUT_DURATION_MS,
        coverage: Coverage {
            current,
            baseline,
            week,
        },
        cohorts,
    })
}

fn scan_baseline(
    statement: &mut Statement<'_>,
    current_start: i64,
    days: usize,
    cohorts: &[(CohortKey, (usize, Vec<Sample>))],
    signals: &mut HashMap<CohortKey, ThroughputSignals>,
    agent_scope: RequestHealthAgentScope,
) -> rusqlite::Result<(WindowCoverage, HashMap<CohortKey, Vec<Sample>>)> {
    let mut samples: HashMap<_, Vec<Sample>> = cohorts
        .iter()
        .map(|(key, _)| (key.clone(), Vec::new()))
        .collect();
    if samples.is_empty() {
        return Ok((WindowCoverage::default(), samples));
    }
    let mut coverage = WindowCoverage::default();
    let mut end = current_start;
    for day in 0..days {
        let start = end.saturating_sub(BASELINE_HOURS * SECONDS_PER_HOUR);
        let limit = SCAN_LIMIT / days + usize::from(day < SCAN_LIMIT % days);
        let daily_coverage = scan_window(
            statement,
            start,
            end,
            limit,
            signals,
            agent_scope,
            |key, sample, _| {
                if let Some(cohort_samples) = samples.get_mut(&key) {
                    cohort_samples.push(sample);
                }
            },
        )?;
        coverage.scanned_rows += daily_coverage.scanned_rows;
        coverage.sample_capped |= daily_coverage.sample_capped;
        end = start;
    }
    Ok((coverage, samples))
}

fn scan_window(
    statement: &mut Statement<'_>,
    start: i64,
    end: i64,
    limit: usize,
    signals: &mut HashMap<CohortKey, ThroughputSignals>,
    agent_scope: RequestHealthAgentScope,
    mut record_sample: impl FnMut(CohortKey, Sample, usize),
) -> rusqlite::Result<WindowCoverage> {
    let mut rows = statement.query(params![start, end, limit + 1])?;
    let mut coverage = WindowCoverage::default();
    while let Some(row) = rows.next()? {
        if coverage.scanned_rows == limit {
            coverage.sample_capped = true;
            break;
        }
        coverage.scanned_rows += 1;
        if !row.get::<_, bool>(14)? || !matches_agent_scope(row, agent_scope)? {
            continue;
        }
        // Count rejections from the same bounded rows as the speed samples.
        // No second query and no raw error text leaves this function.
        accumulate_signals(row, signals)?;
        if let Some((key, sample)) = sample_from_row(row)? {
            record_sample(key, sample, coverage.scanned_rows);
        }
    }
    Ok(coverage)
}

fn matches_agent_scope(
    row: &rusqlite::Row<'_>,
    agent_scope: RequestHealthAgentScope,
) -> rusqlite::Result<bool> {
    let expected = match agent_scope {
        RequestHealthAgentScope::All => return Ok(true),
        RequestHealthAgentScope::Main => false,
        RequestHealthAgentScope::Subagent => true,
    };
    if row.get_ref(1)?.as_str().ok() != Some("codex") {
        return Ok(false);
    }
    Ok(logged_codex_agent_role(row.get_ref(13)?.as_str().ok()) == Some(expected))
}

fn accumulate_signals(
    row: &rusqlite::Row<'_>,
    signals: &mut HashMap<CohortKey, ThroughputSignals>,
) -> rusqlite::Result<()> {
    let status_code: i64 = row.get(9)?;
    let mut observed = ThroughputSignals::default();
    let failure_code: Option<String> = row.get(12)?;
    match failure_code.as_deref() {
        Some("cc_switch_admission_queue_timeout") => observed.local_queue += 1,
        Some("account_protocol_mismatch") => observed.protocol_mismatch += 1,
        _ => match status_code {
            429 => observed.rate_limited += 1,
            403 => {
                // A bare 403 can be an auth failure. Only usage/quota wording is
                // evidence of a limit; the message itself is never serialized.
                let message: Option<String> = row.get(10)?;
                let lower = message.unwrap_or_default().to_ascii_lowercase();
                if lower.contains("limit") || lower.contains("quota") {
                    observed.rate_limited += 1;
                }
            }
            502..=504 => observed.upstream_unavailable += 1,
            424 => observed.stream_interrupted += 1,
            _ => {}
        },
    }
    if observed.is_empty() {
        return Ok(());
    }
    let Some(app_type) = routing_key(row, 1)?.and_then(|text| text.parse().ok()) else {
        return Ok(());
    };
    let (Some(provider_id), Some(model)) = (routing_key(row, 2)?, routing_key(row, 3)?) else {
        return Ok(());
    };
    let key = CohortKey {
        app_type,
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
    };
    *signals.entry(key).or_default() += observed;
    Ok(())
}

fn sample_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<(CohortKey, Sample)>> {
    if !row.get::<_, bool>(0)? {
        return Ok(None);
    }
    let ttft_ms = row.get::<_, Option<i64>>(7)?;
    let output_tokens: i64 = row.get(5)?;
    let Some(duration_ms) = decode_window_ms(row.get(6)?, ttft_ms, row.get::<_, Option<i64>>(8)?)
    else {
        return Ok(None);
    };
    if output_tokens < MINIMUM_OUTPUT_TOKENS || duration_ms < MINIMUM_OUTPUT_DURATION_MS {
        return Ok(None);
    }
    let Some(app_type) = routing_key(row, 1)?.and_then(|text| text.parse().ok()) else {
        return Ok(None);
    };
    let (Some(provider_id), Some(model)) = (routing_key(row, 2)?, routing_key(row, 3)?) else {
        return Ok(None);
    };
    let input_tokens: i64 = row.get(4)?;
    Ok(Some((
        CohortKey {
            app_type,
            provider_id: provider_id.to_owned(),
            model: model.to_owned(),
        },
        Sample {
            // The stored first-token timing is the first collected stream
            // event, so this is an estimate of the observed output rate.
            output_tokens_per_second: output_tokens as f64 * 1000.0 / duration_ms as f64,
            ttft_ms,
            input_tokens: (input_tokens > 0).then_some(input_tokens),
        },
    )))
}

fn routing_key<'row>(
    row: &'row rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<&'row str>> {
    Ok(row
        .get_ref(column)?
        .as_str()
        .ok()
        .filter(|value| !value.is_empty() && value.len() <= MAX_ROUTING_KEY_BYTES))
}

fn summarize(samples: &[Sample]) -> ThroughputWindow {
    let mut output_rates: Vec<_> = samples
        .iter()
        .map(|sample| sample.output_tokens_per_second)
        .collect();
    output_rates.sort_unstable_by(f64::total_cmp);
    let mut ttft_values: Vec<_> = samples.iter().filter_map(|sample| sample.ttft_ms).collect();
    ttft_values.sort_unstable();
    let mut input_values: Vec<_> = samples
        .iter()
        .filter_map(|sample| sample.input_tokens)
        .collect();
    input_values.sort_unstable();
    ThroughputWindow {
        sample_count: samples.len(),
        output_tokens_per_second_p50: median(&output_rates, |value| value),
        output_tokens_per_second_max: output_rates.last().copied(),
        ttft_p50_ms: median(&ttft_values, |value| value as f64),
        ttft_p95_ms: (ttft_values.len() * 95)
            .div_ceil(100)
            .checked_sub(1)
            .map(|index| ttft_values[index]),
        input_tokens_p50: median(&input_values, |value| value as f64),
    }
}

fn median<T: Copy>(values: &[T], to_number: impl Fn(T) -> f64) -> Option<f64> {
    let lower = *values.get(values.len().saturating_sub(1) / 2)?;
    let upper = values[values.len() / 2];
    Some((to_number(lower) + to_number(upper)) / 2.0)
}

fn compare(
    current: &ThroughputWindow,
    baseline: &ThroughputWindow,
    week: &ThroughputWindow,
) -> Comparison {
    let ratio = |reference: &ThroughputWindow| {
        if current.sample_count < MINIMUM_SAMPLES || reference.sample_count < MINIMUM_SAMPLES {
            return None;
        }
        Some(current.output_tokens_per_second_p50? / reference.output_tokens_per_second_p50?)
    };
    let baseline_ratio = ratio(baseline);
    let week_ratio = ratio(week);
    let lowest_ratio = baseline_ratio
        .into_iter()
        .chain(week_ratio)
        .reduce(f64::min);
    let slowdown_limit = 1.0 - f64::from(SLOWDOWN_THRESHOLD_PERCENT) / 100.0;
    let status = match lowest_ratio {
        None => ComparisonStatus::InsufficientData,
        Some(ratio) if ratio <= slowdown_limit => ComparisonStatus::Slower,
        Some(_) => ComparisonStatus::WithinBaseline,
    };
    Comparison {
        baseline_ratio,
        week_ratio,
        slowdown_percent: lowest_ratio.map(|ratio| ((1.0 - ratio) * 100.0).max(0.0)),
        status,
    }
}

fn scope(conn: &Connection, key: CohortKey) -> rusqlite::Result<Scope> {
    let provider_name = provider_display_name(conn, &key.provider_id, &key.app_type)?;
    let open_ai_official = if key.app_type == AppType::Codex {
        conn.query_row(
            "SELECT name, settings_config, category, meta
             FROM providers WHERE id = ?1 AND app_type = ?2",
            params![&key.provider_id, key.app_type.as_str()],
            |row| {
                let settings_config: String = row.get(1)?;
                let meta: String = row.get(3)?;
                Ok(Provider {
                    id: key.provider_id.clone(),
                    name: row.get(0)?,
                    settings_config: serde_json::from_str(&settings_config)
                        .unwrap_or_else(|_| serde_json::json!({})),
                    website_url: None,
                    category: row.get(2)?,
                    created_at: None,
                    sort_index: None,
                    notes: None,
                    meta: Some(serde_json::from_str::<ProviderMeta>(&meta).unwrap_or_default()),
                    icon: None,
                    icon_color: None,
                    in_failover_queue: false,
                })
            },
        )
        .optional()?
        .is_some_and(|provider| {
            crate::proxy::providers::is_openai_official_codex_provider(&provider)
        })
    } else {
        false
    };
    Ok(Scope {
        open_ai_official,
        app_type: key.app_type,
        provider_id: safe_label(&key.provider_id, true),
        provider_name,
        model: safe_label(&key.model, true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::services::sql_helpers::{
        INPUT_TOKEN_SEMANTICS_FRESH, INPUT_TOKEN_SEMANTICS_LEGACY, INPUT_TOKEN_SEMANTICS_TOTAL,
    };

    const NOW: i64 = 1_800_000_000;
    const CURRENT_START: i64 = NOW - SECONDS_PER_HOUR;
    const BASELINE_START: i64 = CURRENT_START - BASELINE_HOURS * SECONDS_PER_HOUR;
    const WEEK_START: i64 = CURRENT_START - WEEK_HOURS * SECONDS_PER_HOUR;

    struct Log<'a> {
        source: &'a str,
        status: i64,
        error: Option<&'a str>,
        streaming: bool,
        app: &'a str,
        provider: &'a str,
        model: &'a str,
        input_tokens: i64,
        cache_read_tokens: i64,
        cache_creation_tokens: i64,
        input_token_semantics: i64,
        output_tokens: i64,
        latency_ms: i64,
        first_event_ms: Option<i64>,
        duration_ms: Option<i64>,
    }

    impl Default for Log<'_> {
        fn default() -> Self {
            Self {
                source: "proxy",
                status: 200,
                error: None,
                streaming: true,
                app: "codex",
                provider: "codex-official",
                model: "model-example",
                input_tokens: 120,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                input_token_semantics: INPUT_TOKEN_SEMANTICS_LEGACY,
                output_tokens: 60,
                latency_ms: 1250,
                first_event_ms: Some(250),
                duration_ms: None,
            }
        }
    }

    fn insert(conn: &Connection, created_at: i64, log: Log<'_>) {
        conn.execute(
            "INSERT INTO proxy_request_logs (
                request_id, created_at, data_source, status_code, error_message,
                is_streaming, app_type, provider_id, model, input_tokens, output_tokens,
                cache_read_tokens, cache_creation_tokens, input_token_semantics,
                latency_ms, first_token_ms, duration_ms
            ) VALUES (
                (SELECT 'stream-' || (COALESCE(MAX(rowid), 0) + 1) FROM proxy_request_logs),
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16
            )",
            params![
                created_at,
                log.source,
                log.status,
                log.error,
                log.streaming,
                log.app,
                log.provider,
                log.model,
                log.input_tokens,
                log.output_tokens,
                log.cache_read_tokens,
                log.cache_creation_tokens,
                log.input_token_semantics,
                log.latency_ms,
                log.first_event_ms,
                log.duration_ms,
            ],
        )
        .unwrap();
    }

    #[test]
    fn throughput_does_not_charge_pre_content_stall_to_generation_speed() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(
            &conn,
            NOW,
            Log {
                output_tokens: 270,
                // Request-relative first content at 228s and request end at
                // 260s gives a 32s generation window. duration_ms starts at
                // the first upstream byte, so it has a different origin.
                latency_ms: 260_000,
                first_event_ms: Some(228_000),
                duration_ms: Some(237_000),
                ..Log::default()
            },
        );
        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        let cohort = &snapshot.cohorts[0];
        // 270 tokens / 32s = 8.4375 tok/s.
        assert_eq!(cohort.current.output_tokens_per_second_p50, Some(8.4375));
        assert_eq!(cohort.current.output_tokens_per_second_max, Some(8.4375));
    }

    #[test]
    fn throughput_normalizes_mixed_input_token_semantics() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(
            &conn,
            NOW,
            Log {
                input_tokens: 1000,
                cache_read_tokens: 300,
                cache_creation_tokens: 200,
                input_token_semantics: INPUT_TOKEN_SEMANTICS_TOTAL,
                ..Log::default()
            },
        );
        insert(
            &conn,
            NOW,
            Log {
                input_tokens: 700,
                input_token_semantics: INPUT_TOKEN_SEMANTICS_FRESH,
                ..Log::default()
            },
        );
        insert(
            &conn,
            NOW,
            Log {
                input_tokens: 1000,
                cache_read_tokens: 100,
                input_token_semantics: INPUT_TOKEN_SEMANTICS_LEGACY,
                ..Log::default()
            },
        );

        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        assert_eq!(snapshot.cohorts[0].current.sample_count, 3);
        assert_eq!(snapshot.cohorts[0].current.input_tokens_p50, Some(700.0));
    }

    #[test]
    fn throughput_recent_day_and_week_observe_exact_boundaries() {
        for current_minutes in [1, 60] {
            assert_window_boundaries(current_minutes);
        }
    }

    fn assert_window_boundaries(current_minutes: u16) {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        let current_start = NOW - i64::from(current_minutes) * SECONDS_PER_MINUTE;
        let baseline_start = current_start - BASELINE_HOURS * SECONDS_PER_HOUR;
        let week_start = current_start - WEEK_HOURS * SECONDS_PER_HOUR;
        for (timestamp, output_tokens) in [
            (NOW + 1, 1000),
            (NOW, 40),
            (current_start, 60),
            (current_start - 1, 100),
            (baseline_start, 80),
            (baseline_start - 1, 40),
            (week_start, 40),
            (week_start - 1, 1000),
        ] {
            insert(
                &conn,
                timestamp,
                Log {
                    output_tokens,
                    ..Log::default()
                },
            );
        }
        let snapshot = snapshot(&conn, NOW, current_minutes).unwrap();
        assert_eq!(snapshot.current_minutes, current_minutes);
        let cohort = &snapshot.cohorts[0];
        assert_eq!(cohort.current.sample_count, 2);
        assert_eq!(cohort.current.output_tokens_per_second_p50, Some(50.0));
        assert_eq!(cohort.current.output_tokens_per_second_max, Some(60.0));
        assert_eq!(cohort.baseline.sample_count, 2);
        assert_eq!(cohort.baseline.output_tokens_per_second_p50, Some(90.0));
        assert_eq!(cohort.baseline.output_tokens_per_second_max, Some(100.0));
        assert_eq!(cohort.week.sample_count, 4);
        assert_eq!(cohort.week.output_tokens_per_second_p50, Some(60.0));
        assert_eq!(cohort.week.output_tokens_per_second_max, Some(100.0));
        assert_eq!(cohort.comparison.status, ComparisonStatus::InsufficientData);
        assert_eq!(cohort.comparison.baseline_ratio, None);
        assert_eq!(cohort.comparison.week_ratio, None);
        assert_eq!(cohort.current.ttft_p50_ms, Some(250.0));
        assert_eq!(cohort.current.ttft_p95_ms, Some(250));
        assert_eq!(cohort.current.input_tokens_p50, Some(120.0));
    }

    #[test]
    fn throughput_uses_only_valid_recorded_streams_and_exact_routes() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for log in [
            Log {
                streaming: false,
                ..Log::default()
            },
            Log {
                source: "codex_session",
                ..Log::default()
            },
            Log {
                status: 503,
                ..Log::default()
            },
            Log {
                error: Some("fixture failure"),
                ..Log::default()
            },
            Log {
                first_event_ms: None,
                ..Log::default()
            },
            Log {
                first_event_ms: Some(-4),
                ..Log::default()
            },
            Log {
                first_event_ms: Some(1250),
                ..Log::default()
            },
            Log {
                first_event_ms: Some(1151),
                ..Log::default()
            },
            Log {
                output_tokens: 7,
                ..Log::default()
            },
        ] {
            insert(&conn, NOW, log);
        }
        for log in [
            Log {
                app: "claude",
                ..Log::default()
            },
            Log {
                provider: "other-provider",
                ..Log::default()
            },
            Log {
                model: "other-model",
                ..Log::default()
            },
        ] {
            insert(&conn, CURRENT_START - 1, log);
        }
        insert(
            &conn,
            NOW,
            Log {
                latency_ms: 100,
                first_event_ms: Some(0),
                output_tokens: 8,
                input_tokens: 0,
                ..Log::default()
            },
        );
        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        assert_eq!(snapshot.coverage.current.scanned_rows, 10);
        let cohort = &snapshot.cohorts[0];
        assert_eq!(cohort.current.sample_count, 1);
        assert_eq!(cohort.current.output_tokens_per_second_p50, Some(80.0));
        assert_eq!(cohort.current.output_tokens_per_second_max, Some(80.0));
        assert_eq!(cohort.current.ttft_p50_ms, Some(0.0));
        assert_eq!(cohort.current.input_tokens_p50, None);
        assert_eq!(cohort.week.sample_count, 0);
        assert_eq!(cohort.baseline.sample_count, 0);
        assert_eq!(cohort.week.output_tokens_per_second_max, None);
        assert_eq!(cohort.baseline.output_tokens_per_second_max, None);
        assert_eq!(snapshot.cohorts.len(), 1);
    }

    #[test]
    fn throughput_separates_local_queue_and_account_mismatch_from_upstream_limits() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(&conn, NOW, Log::default());
        for (status, source, code) in [
            (429, "proxy", "cc_switch_admission_queue_timeout"),
            (502, "upstream_sse", "account_protocol_mismatch"),
        ] {
            insert(
                &conn,
                NOW,
                Log {
                    status,
                    ..Log::default()
                },
            );
            conn.execute(
                "UPDATE proxy_request_logs SET failure_source = ?1, failure_code = ?2 WHERE status_code = ?3",
                params![source, code, status],
            ).unwrap();
        }
        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        let signals = snapshot.cohorts[0].signals.current;
        assert_eq!((signals.rate_limited, signals.upstream_unavailable), (0, 0));
        assert_eq!((signals.local_queue, signals.protocol_mismatch), (1, 1));
    }

    #[test]
    fn throughput_reports_cohort_signals_without_serializing_error_text() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(&conn, NOW, Log::default());
        insert(
            &conn,
            NOW,
            Log {
                status: 429,
                ..Log::default()
            },
        );
        insert(
            &conn,
            NOW,
            Log {
                status: 403,
                error: Some("daily usage limit reached for fixture account"),
                ..Log::default()
            },
        );
        // A 403 without quota wording is an auth failure, not a rate limit.
        insert(
            &conn,
            NOW,
            Log {
                status: 403,
                error: Some("fixture invalid api key"),
                ..Log::default()
            },
        );
        for status in [503, 503, 424] {
            insert(
                &conn,
                NOW,
                Log {
                    status,
                    ..Log::default()
                },
            );
        }
        insert(
            &conn,
            CURRENT_START - 1,
            Log {
                status: 429,
                ..Log::default()
            },
        );
        insert(
            &conn,
            CURRENT_START - 1,
            Log {
                status: 502,
                ..Log::default()
            },
        );
        // A different route must not inherit this cohort's signals.
        insert(
            &conn,
            NOW,
            Log {
                status: 429,
                provider: "other-provider",
                ..Log::default()
            },
        );

        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        assert_eq!(snapshot.cohorts.len(), 1);
        let cohort = &snapshot.cohorts[0];
        assert_eq!(cohort.current.sample_count, 1);
        assert_eq!(
            cohort.signals.current,
            ThroughputSignals {
                rate_limited: 2,
                upstream_unavailable: 2,
                stream_interrupted: 1,
                local_queue: 0,
                protocol_mismatch: 0,
            }
        );
        assert_eq!(
            cohort.signals.baseline,
            ThroughputSignals {
                rate_limited: 1,
                upstream_unavailable: 1,
                stream_interrupted: 0,
                local_queue: 0,
                protocol_mismatch: 0,
            }
        );
        let serialized = serde_json::to_string(&snapshot).unwrap();
        assert!(!serialized.contains("daily usage limit"));
        assert!(!serialized.contains("invalid api key"));
        assert!(serialized.contains("outputTokensPerSecondMax"));
    }

    #[test]
    fn throughput_signal_counts_stay_bounded_across_repeated_scans() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(&conn, NOW, Log::default());
        conn.execute(
            "WITH RECURSIVE history(id) AS (
                 VALUES(1) UNION ALL SELECT id + 1 FROM history WHERE id < ?1
             )
             INSERT INTO proxy_request_logs (
                 request_id, created_at, data_source, status_code, is_streaming,
                 app_type, provider_id, model, latency_ms
             )
             SELECT 'fixture-reject-' || id, ?2, 'proxy', 429, 1,
                    'codex', 'codex-official', 'model-example', 20
             FROM history",
            params![SCAN_LIMIT * 2, NOW - 1],
        )
        .unwrap();
        let mut previous = None;
        for _ in 0..3 {
            let snapshot = snapshot(&conn, NOW, 60).unwrap();
            assert_eq!(snapshot.coverage.current.scanned_rows, SCAN_LIMIT);
            assert!(snapshot.coverage.current.sample_capped);
            let signals = snapshot.cohorts[0].signals.current.rate_limited;
            assert!(signals <= SCAN_LIMIT);
            if let Some(previous) = previous {
                assert_eq!(signals, previous);
            }
            previous = Some(signals);
        }
        let plan: String = conn
            .query_row(
                &format!("EXPLAIN QUERY PLAN {}", window_sql()),
                params![NOW - 60, NOW + 1, SCAN_LIMIT + 1],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_request_logs_created_at"), "{plan}");
    }

    #[test]
    fn throughput_prefers_measured_duration_and_rejects_invalid_measurements() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for duration_ms in [-1, 0, MINIMUM_OUTPUT_DURATION_MS - 1] {
            insert(
                &conn,
                NOW,
                Log {
                    first_event_ms: Some(250),
                    duration_ms: Some(duration_ms),
                    ..Log::default()
                },
            );
        }
        insert(
            &conn,
            NOW,
            Log {
                duration_ms: Some(500),
                first_event_ms: None,
                ..Log::default()
            },
        );
        let measured = snapshot(&conn, NOW, 60).unwrap();
        let current = &measured.cohorts[0].current;
        assert_eq!(current.sample_count, 1);
        assert_eq!(current.output_tokens_per_second_p50, Some(120.0));
        assert_eq!(current.output_tokens_per_second_max, Some(120.0));
        assert_eq!(current.ttft_p50_ms, None);
        assert_eq!(current.ttft_p95_ms, None);

        for log in [
            Log {
                latency_ms: 500,
                duration_ms: Some(100),
                first_event_ms: Some(0),
                ..Log::default()
            },
            Log {
                first_event_ms: None,
                ..Log::default()
            },
            Log::default(),
        ] {
            insert(&conn, NOW, log);
        }
        let mixed = snapshot(&conn, NOW, 60).unwrap();
        let current = &mixed.cohorts[0].current;
        assert_eq!(current.sample_count, 3);
        assert_eq!(current.output_tokens_per_second_p50, Some(120.0));
        assert_eq!(current.output_tokens_per_second_max, Some(120.0));
        assert_eq!(current.ttft_p50_ms, Some(125.0));
        assert_eq!(current.ttft_p95_ms, Some(250));
    }

    #[test]
    fn throughput_detects_slowdown_only_after_enough_matching_measurements() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        for _ in 0..MINIMUM_SAMPLES {
            insert(&conn, NOW, Log::default());
            insert(
                &conn,
                CURRENT_START - 1,
                Log {
                    output_tokens: 80,
                    ..Log::default()
                },
            );
            insert(
                &conn,
                BASELINE_START - 1,
                Log {
                    output_tokens: 40,
                    ..Log::default()
                },
            );
        }
        let slowdown = snapshot(&conn, NOW, 60).unwrap();
        let comparison = &slowdown.cohorts[0].comparison;
        assert_eq!(comparison.status, ComparisonStatus::Slower);
        assert_eq!(comparison.baseline_ratio, Some(0.75));
        assert_eq!(comparison.week_ratio, Some(1.0));
        assert_eq!(comparison.slowdown_percent, Some(25.0));
        for _ in 0..=MINIMUM_SAMPLES {
            insert(
                &conn,
                NOW,
                Log {
                    output_tokens: 100,
                    ..Log::default()
                },
            );
        }
        let healthy = snapshot(&conn, NOW, 60).unwrap();
        assert_eq!(
            healthy.cohorts[0].comparison.status,
            ComparisonStatus::WithinBaseline
        );
        assert_eq!(healthy.cohorts[0].comparison.slowdown_percent, Some(0.0));
    }

    #[test]
    fn throughput_bounds_indexed_rows_in_each_window_even_with_a_busy_import() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "WITH RECURSIVE history(id) AS (
                VALUES(1) UNION ALL SELECT id + 1 FROM history WHERE id < ?1
             )
             INSERT INTO proxy_request_logs (request_id, app_type, provider_id, model,
                 latency_ms, status_code, created_at, data_source)
             SELECT 'fixture-' || id, 'codex', 'fixture', 'fixture', 500, 200, ?2, 'codex_session'
             FROM history",
            params![SCAN_LIMIT * 2, NOW - 1],
        )
        .unwrap();
        insert(&conn, NOW, Log::default());
        insert(&conn, CURRENT_START - 1, Log::default());
        insert(&conn, WEEK_START, Log::default());
        for (current_minutes, week_samples) in [(1, 1), (60, 2)] {
            for _ in 0..3 {
                let snapshot = snapshot(&conn, NOW, current_minutes).unwrap();
                assert_eq!(snapshot.coverage.current.scanned_rows, SCAN_LIMIT);
                assert!(snapshot.coverage.current.sample_capped);
                assert_eq!(snapshot.coverage.baseline.scanned_rows, 1);
                assert!(!snapshot.coverage.baseline.sample_capped);
                assert_eq!(snapshot.coverage.week.scanned_rows, week_samples);
                assert!(!snapshot.coverage.week.sample_capped);
                assert_eq!(snapshot.cohorts[0].week.sample_count, week_samples);
            }
        }
        let plan: String = conn
            .query_row(
                &format!("EXPLAIN QUERY PLAN {}", window_sql()),
                params![CURRENT_START, NOW + 1, SCAN_LIMIT + 1],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_request_logs_created_at"), "{plan}");
    }

    #[test]
    fn throughput_week_keeps_older_matching_samples_when_the_latest_day_is_capped() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        insert(&conn, NOW, Log::default());
        insert(&conn, BASELINE_START - 1, Log::default());
        insert(
            &conn,
            WEEK_START,
            Log {
                provider: "other-provider",
                ..Log::default()
            },
        );
        conn.execute(
            "WITH RECURSIVE day(id) AS (
                VALUES(1) UNION ALL SELECT id + 1 FROM day WHERE id < ?1
             )
             INSERT INTO proxy_request_logs (request_id, app_type, provider_id, model,
                 is_streaming, output_tokens, latency_ms, first_token_ms, status_code, created_at)
             SELECT 'busy-' || id, 'codex', 'codex-official', 'model-example',
                 1, 60, 1250, 250, 200, ?2 FROM day",
            params![SCAN_LIMIT + 1, CURRENT_START - 1],
        )
        .unwrap();

        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        let recent_day_budget = SCAN_LIMIT.div_ceil(WEEK_DAYS);
        assert_eq!(snapshot.coverage.baseline.scanned_rows, SCAN_LIMIT);
        assert!(snapshot.coverage.baseline.sample_capped);
        assert_eq!(snapshot.coverage.week.scanned_rows, recent_day_budget + 2);
        assert!(snapshot.coverage.week.sample_capped);
        assert_eq!(snapshot.cohorts[0].baseline.sample_count, SCAN_LIMIT);
        assert_eq!(snapshot.cohorts[0].week.sample_count, recent_day_budget + 1);
    }

    #[test]
    fn throughput_caps_cohorts_and_redacts_unsafe_display_values() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config)
             VALUES ('codex-official', 'codex', 'password=fixture-marker', '{}')",
            [],
        )
        .unwrap();
        for index in 0..MAX_COHORTS + 1 {
            let model = format!("example-{index}");
            insert(
                &conn,
                NOW - 1,
                Log {
                    model: &model,
                    ..Log::default()
                },
            );
        }
        insert(
            &conn,
            NOW,
            Log {
                model: "https://example.test/model?token=fixture",
                ..Log::default()
            },
        );
        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        assert_eq!(snapshot.cohorts.len(), MAX_COHORTS);
        let scope = serde_json::to_value(&snapshot.cohorts[0].scope).unwrap();
        assert_eq!(scope["appType"], "codex");
        assert_eq!(scope["providerId"], "codex-official");
        assert_eq!(scope["openAiOfficial"], true);
        assert!(scope["providerName"].is_null());
        assert!(scope["model"].is_null());
        assert_eq!(
            snapshot.cohorts[1].scope.model.as_deref(),
            Some("example-6")
        );
    }

    #[test]
    fn throughput_marks_managed_codex_oauth_routes_as_openai_official() {
        let db = Database::memory().unwrap();
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config, meta)
             VALUES ('managed-route', 'codex', 'Managed route', '{}',
                     '{\"providerType\":\"codex_oauth\"}')",
            [],
        )
        .unwrap();
        insert(
            &conn,
            NOW,
            Log {
                provider: "managed-route",
                ..Log::default()
            },
        );

        let snapshot = snapshot(&conn, NOW, 60).unwrap();
        let scope = serde_json::to_value(&snapshot.cohorts[0].scope).unwrap();
        assert_eq!(scope["providerId"], "managed-route");
        assert_eq!(scope["openAiOfficial"], true);
    }
}
