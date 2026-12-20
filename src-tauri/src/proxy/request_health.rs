//! Provider-neutral request diagnostics and conservative transport optimization.
//!
//! This module deliberately operates on the final JSON body immediately before
//! serialization. It never stores prompt text, tool arguments, or tool output.
//! Diagnostics contain only byte counts, item kinds, structural findings, and
//! redacted routing identifiers.

pub(super) mod failure;
pub(crate) mod openai_status;
pub(crate) mod overview;
pub(super) mod retries;
pub(crate) mod runtime;
mod throughput;

use super::forwarder::FinalizedRequestPayload;
use crate::app_config::AppType;
use crate::settings::{RequestHealthConfig, RequestHealthReviewMode, RequestOptimizationMode};
use rusqlite::{params, Connection, OptionalExtension};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
#[cfg(target_os = "windows")]
use std::time::Duration;
#[cfg(any(target_os = "windows", test))]
use tokio::sync::oneshot;

const MAX_DIAGNOSTICS: usize = 100;
#[cfg(any(target_os = "windows", test))]
const MAX_APPROVED_PAYLOADS: usize = 100;
const LARGE_ITEM_BYTES: usize = 64 * 1024;
const ESTIMATED_BYTES_PER_TOKEN: usize = 4;
#[cfg(target_os = "windows")]
const MIN_REVIEW_TIMEOUT_SECONDS: u64 = 15;

#[cfg(target_os = "windows")]
const MAX_REVIEW_TIMEOUT_SECONDS: u64 = 300;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RequestHealthAgentScope {
    #[default]
    All,
    Main,
    Subagent,
}

/// A child can reuse a parent session ID. Only request-bound telemetry is
/// evidence of the role of an individual logged request.
fn logged_codex_agent_role(telemetry: Option<&str>) -> Option<bool> {
    #[derive(Deserialize)]
    struct Role {
        #[serde(rename = "isSubagent", alias = "is_subagent")]
        is_subagent: Option<bool>,
    }

    let telemetry = telemetry.filter(|value| value.len() <= 4096)?;
    serde_json::from_str::<Role>(telemetry).ok()?.is_subagent
}

fn safe_label(value: &str, identifier: bool) -> Option<String> {
    const MAX_LABEL_BYTES: usize = 128;
    if value.is_empty()
        || value.len() > MAX_LABEL_BYTES
        || value.chars().any(char::is_control)
        || (identifier
            && !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':')
            }))
    {
        return None;
    }
    let redacted = super::codex_error_capture::redact(value, MAX_LABEL_BYTES);
    (redacted == value).then_some(redacted)
}

fn provider_display_name(
    conn: &Connection,
    provider_id: &str,
    app: &AppType,
) -> rusqlite::Result<Option<String>> {
    let mut statement =
        conn.prepare_cached("SELECT name FROM providers WHERE id = ?1 AND app_type = ?2")?;
    statement
        .query_row(params![provider_id, app.as_str()], |row| {
            let name = row.get_ref(0)?.as_str().unwrap_or_default().trim();
            Ok(safe_label(name, false))
        })
        .optional()
        .map(Option::flatten)
}

#[derive(Debug, Clone)]
pub(crate) struct RequestHealthContext<'a> {
    pub trace_id: Option<&'a str>,
    pub session_id: &'a str,
    pub app_type: &'a str,
    pub provider_id: &'a str,
    pub provider_name: &'a str,
    pub model: &'a str,
    pub endpoint: &'a str,
    pub wire_responses: bool,
    pub client_request_bytes: usize,
    pub compaction_request: bool,
    pub session_client_provided: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RequestHealthBreakdown {
    pub category: String,
    pub item_count: usize,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RequestHealthFinding {
    pub code: String,
    pub severity: String,
    pub count: usize,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestHealthDiagnostic {
    pub generated_at: String,
    pub trace_id: Option<String>,
    pub session_id: String,
    pub app_type: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model: String,
    pub endpoint: String,
    pub client_request_bytes: usize,
    pub original_bytes: usize,
    pub optimized_bytes: usize,
    pub bytes_removed: usize,
    pub threshold_bytes: usize,
    pub threshold_exceeded: bool,
    pub estimated_input_tokens: usize,
    pub max_input_tokens: usize,
    pub token_limit_exceeded: bool,
    pub blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_action: Option<String>,
    pub item_count: usize,
    pub largest_item_bytes: usize,
    pub largest_item_category: Option<String>,
    pub media_bytes: usize,
    pub media_items: usize,
    pub media_dominated: bool,
    pub dominant_category: Option<String>,
    pub recommended_action: String,
    pub optimization_mode: RequestOptimizationMode,
    pub optimization_applied: bool,
    pub compaction_request: bool,
    pub compaction_recommended: bool,
    pub session_client_provided: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_input_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_input_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anomaly: Option<RequestHealthFinding>,
    pub findings: Vec<RequestHealthFinding>,
    pub breakdown: Vec<RequestHealthBreakdown>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestHealthSnapshot {
    pub config: RequestHealthConfig,
    pub diagnostics: Vec<RequestHealthDiagnostic>,
    pub contract: crate::proxy::openai_contract::OpenAIResponsesContractStatus,
}

#[derive(Default)]
struct Analysis {
    item_count: usize,
    largest_item_bytes: usize,
    largest_item_category: Option<String>,
    breakdown: HashMap<String, (usize, usize)>,
    calls: HashSet<String>,
    duplicate_calls: usize,
    outputs: Vec<String>,
    media_bytes: usize,
    media_items: usize,
}

fn recommended_action(
    media_dominated: bool,
    token_limit_exceeded: bool,
    anomaly: bool,
) -> &'static str {
    if media_dominated {
        "continue_once"
    } else if token_limit_exceeded || anomaly {
        "summarize_and_restart"
    } else {
        "inspect"
    }
}

#[cfg(target_os = "windows")]
fn current_time_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

static DIAGNOSTICS: OnceLock<Mutex<VecDeque<RequestHealthDiagnostic>>> = OnceLock::new();
static SESSION_REVIEW_RISKS: OnceLock<Mutex<HashMap<String, RequestHealthFinding>>> =
    OnceLock::new();
#[cfg(any(target_os = "windows", test))]
static PENDING_REVIEWS: OnceLock<Mutex<HashMap<String, PendingReview>>> = OnceLock::new();
#[cfg(any(target_os = "windows", test))]
static APPROVED_PAYLOADS: OnceLock<Mutex<VecDeque<ApprovedPayload>>> = OnceLock::new();
static ACTIVE_SUMMARY_HANDOFFS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewDecision {
    ContinueOnce,
    #[cfg(target_os = "windows")]
    Block,
    SummarizeAndRestart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreflightReviewOutcome {
    NotRequired,
    #[cfg_attr(not(any(target_os = "windows", test)), expect(dead_code))]
    ContinueOnce,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    SummarizeAndRestart,
}

#[cfg(any(target_os = "windows", test))]
struct PendingReview {
    trace_id: String,
    session_id: String,
    body_hash: String,
    dispatch_hash: String,
    sender: oneshot::Sender<ReviewDecision>,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ApprovedPayload {
    trace_id: String,
    session_id: String,
    body_hash: String,
    dispatch_hash: String,
}

#[cfg(target_os = "windows")]
struct PendingReviewGuard {
    token: String,
    body_hash: String,
}

#[cfg(target_os = "windows")]
impl Drop for PendingReviewGuard {
    fn drop(&mut self) {
        let _ = resolve_pending_review(&self.token, &self.body_hash, ReviewDecision::Block);
    }
}

fn diagnostics_store() -> &'static Mutex<VecDeque<RequestHealthDiagnostic>> {
    DIAGNOSTICS.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_DIAGNOSTICS)))
}

fn session_review_risks() -> &'static Mutex<HashMap<String, RequestHealthFinding>> {
    SESSION_REVIEW_RISKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(any(target_os = "windows", test))]
fn pending_reviews() -> &'static Mutex<HashMap<String, PendingReview>> {
    PENDING_REVIEWS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(any(target_os = "windows", test))]
fn approved_payloads() -> &'static Mutex<VecDeque<ApprovedPayload>> {
    APPROVED_PAYLOADS.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_APPROVED_PAYLOADS)))
}

fn active_summary_handoffs() -> &'static Mutex<HashSet<String>> {
    ACTIVE_SUMMARY_HANDOFFS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) struct SummaryHandoffGuard {
    session_id: String,
}

impl Drop for SummaryHandoffGuard {
    fn drop(&mut self) {
        active_summary_handoffs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.session_id);
    }
}

pub(crate) fn begin_summary_handoff(session_id: &str) -> Option<SummaryHandoffGuard> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return None;
    }
    let mut active = active_summary_handoffs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    active
        .insert(session_id.to_string())
        .then(|| SummaryHandoffGuard {
            session_id: session_id.to_string(),
        })
}

fn summary_handoff_active(session_id: &str) -> bool {
    active_summary_handoffs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(session_id)
}

pub fn snapshot(config: RequestHealthConfig) -> RequestHealthSnapshot {
    let diagnostics = if crate::settings::request_health_diagnostics_active(&config) {
        diagnostics_store()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .rev()
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    RequestHealthSnapshot {
        config,
        diagnostics,
        contract: crate::proxy::openai_contract::status(),
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static REQUEST_JSON_SERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DIAGNOSTIC_SIZE_MEASUREMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static REQUEST_JSON_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DIAGNOSTIC_MEASUREMENT_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn serialize_request_json(body: &Value) -> serde_json::Result<Vec<u8>> {
    #[cfg(test)]
    REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(count.get() + 1));
    let serialized = serde_json::to_vec(body)?;
    #[cfg(test)]
    REQUEST_JSON_BYTES.with(|count| count.set(count.get() + serialized.len()));
    Ok(serialized)
}

pub(super) fn prepare_request_json(
    method: &http::Method,
    body: &mut Value,
    config: &RequestHealthConfig,
    context: RequestHealthContext<'_>,
) -> serde_json::Result<(Option<RequestHealthDiagnostic>, Vec<u8>)> {
    if matches!(method, &http::Method::GET | &http::Method::HEAD) {
        return Ok((None, Vec::new()));
    }
    match inspect_and_serialize(body, config, context)? {
        Some((diagnostic, serialized)) => Ok((Some(diagnostic), serialized)),
        None => Ok((None, serialize_request_json(body)?)),
    }
}

pub(crate) fn inspect_and_serialize(
    body: &mut Value,
    config: &RequestHealthConfig,
    context: RequestHealthContext<'_>,
) -> serde_json::Result<Option<(RequestHealthDiagnostic, Vec<u8>)>> {
    if !crate::settings::request_health_diagnostics_active(config) {
        return Ok(None);
    }

    let optimization_applied = config.optimization_mode == RequestOptimizationMode::Safe;
    let removed = if optimization_applied {
        remove_safe_transport_metadata(body)?
    } else {
        RemovedTransportMetadata::default()
    };
    let (serialized_body, measurements) = serialize_measured_request_json(body, &removed)?;
    let mut analysis = Analysis::default();
    analyze_conversation_items(body, &measurements, &mut analysis);
    let bytes_removed = removed.bytes;
    let optimized_bytes = serialized_body.len();
    let original_bytes = optimized_bytes + bytes_removed;
    let threshold_bytes = config.large_request_threshold_bytes.max(64 * 1024) as usize;
    let threshold_exceeded = optimized_bytes >= threshold_bytes;
    let estimated_input_tokens = optimized_bytes.div_ceil(ESTIMATED_BYTES_PER_TOKEN);
    let max_input_tokens = config.max_codex_input_tokens.max(1) as usize;
    let token_limit_exceeded = estimated_input_tokens > max_input_tokens;
    // Keep this module diagnostic-only. A byte heuristic is not a tokenizer:
    // JSON syntax, tool schemas, and provider-specific transformations make
    // `bytes / 4` unsuitable for rejecting a live Codex turn.
    let blocked = false;

    let mut findings = Vec::new();
    if context.wire_responses {
        findings.extend(
            super::providers::responses_contract::inspect(
                body,
                context.app_type == "codex"
                    && (context.model.starts_with("gpt-") || context.model.starts_with("codex-")),
            )
            .into_iter()
            .map(|finding| RequestHealthFinding {
                code: finding.code.to_string(),
                severity: finding.severity.to_string(),
                count: finding.count,
                detail: finding.detail,
            }),
        );
    }
    let orphaned_outputs = analysis
        .outputs
        .iter()
        .filter(|call_id| !analysis.calls.contains(*call_id))
        .count();
    if orphaned_outputs > 0
        && !(context.wire_responses
            && super::providers::responses_contract::uses_server_history(body))
    {
        findings.push(RequestHealthFinding {
            code: "orphaned_tool_output".to_string(),
            severity: "error".to_string(),
            count: orphaned_outputs,
            detail: format!(
                "{orphaned_outputs} tool output item(s) reference a call_id that is absent from the replayed request history"
            ),
        });
    }
    if analysis.duplicate_calls > 0 {
        findings.push(RequestHealthFinding {
            code: "duplicate_tool_call_id".to_string(),
            severity: "warning".to_string(),
            count: analysis.duplicate_calls,
            detail: format!(
                "{} duplicate tool call identifier(s) were found",
                analysis.duplicate_calls
            ),
        });
    }
    if analysis.largest_item_bytes >= LARGE_ITEM_BYTES {
        findings.push(RequestHealthFinding {
            code: "large_history_item".to_string(),
            severity: "warning".to_string(),
            count: 1,
            detail: format!(
                "The largest replayed item is {} bytes ({})",
                analysis.largest_item_bytes,
                analysis
                    .largest_item_category
                    .as_deref()
                    .unwrap_or("unknown")
            ),
        });
    }
    if threshold_exceeded {
        findings.push(RequestHealthFinding {
            code: "large_request".to_string(),
            severity: "warning".to_string(),
            count: 1,
            detail: format!(
                "The final request body is {optimized_bytes} bytes, above the configured {threshold_bytes}-byte threshold"
            ),
        });
    }
    if token_limit_exceeded {
        findings.push(RequestHealthFinding {
            code: "codex_input_token_limit".to_string(),
            severity: "error".to_string(),
            count: 1,
            detail: format!(
                "The request is estimated at {estimated_input_tokens} input tokens, above the configured {max_input_tokens}-token ceiling"
            ),
        });
    }

    let mut breakdown = analysis
        .breakdown
        .into_iter()
        .map(|(category, (item_count, bytes))| RequestHealthBreakdown {
            category,
            item_count,
            bytes,
        })
        .collect::<Vec<_>>();
    breakdown.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.category.cmp(&right.category))
    });

    let diagnostic = RequestHealthDiagnostic {
        generated_at: chrono::Utc::now().to_rfc3339(),
        trace_id: context.trace_id.map(ToString::to_string),
        session_id: context.session_id.to_string(),
        app_type: context.app_type.to_string(),
        provider_id: context.provider_id.to_string(),
        provider_name: context.provider_name.to_string(),
        model: context.model.to_string(),
        endpoint: diagnostic_endpoint(context.endpoint),
        client_request_bytes: context.client_request_bytes,
        original_bytes,
        optimized_bytes,
        bytes_removed,
        threshold_bytes,
        threshold_exceeded,
        estimated_input_tokens,
        max_input_tokens,
        token_limit_exceeded,
        blocked,
        review_action: None,
        item_count: analysis.item_count,
        largest_item_bytes: analysis.largest_item_bytes,
        largest_item_category: analysis.largest_item_category,
        media_bytes: analysis.media_bytes,
        media_items: analysis.media_items,
        media_dominated: analysis.media_bytes >= optimized_bytes / 2 && analysis.media_bytes > 0,
        dominant_category: breakdown.first().map(|row| row.category.clone()),
        recommended_action: recommended_action(
            analysis.media_bytes >= optimized_bytes / 2 && analysis.media_bytes > 0,
            token_limit_exceeded,
            false,
        )
        .to_string(),
        optimization_mode: config.optimization_mode,
        optimization_applied,
        compaction_request: context.compaction_request,
        compaction_recommended: token_limit_exceeded
            && !context.compaction_request
            && context.app_type == "codex"
            && context.session_client_provided,
        session_client_provided: context.session_client_provided,
        actual_input_tokens: None,
        cached_input_tokens: None,
        fresh_input_tokens: None,
        cache_hit_ratio: None,
        anomaly: None,
        findings,
        breakdown,
    };

    let mut store = diagnostics_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Fallbacks and provider retries share one client trace, not another turn.
    if let Some(trace_id) = context.trace_id.filter(|trace| !trace.is_empty()) {
        store.retain(|previous| {
            !(previous.trace_id.as_deref() == Some(trace_id)
                && previous.session_id == context.session_id
                && previous.app_type == context.app_type)
        });
    }
    if store.len() == MAX_DIAGNOSTICS {
        store.pop_front();
    }
    store.push_back(diagnostic.clone());
    refresh_session_review_risk(&mut store, context.session_id);
    Ok(Some((diagnostic, serialized_body)))
}

/// Attach authoritative upstream usage to the matching finalized request. A
/// sustained anomaly arms a review for the next request; it never tries to
/// recall or block the request whose response supplied this usage.
pub(crate) fn record_usage(
    trace_id: &str,
    input_tokens: u32,
    cache_read_tokens: u32,
) -> Option<RequestHealthFinding> {
    record_usage_using(
        trace_id,
        input_tokens,
        cache_read_tokens,
        crate::settings::current_request_health_diagnostics_active,
        diagnostics_store,
    )
}

fn record_usage_using<'a>(
    trace_id: &str,
    input_tokens: u32,
    cache_read_tokens: u32,
    diagnostics_active: impl FnOnce() -> bool,
    get_store: impl FnOnce() -> &'a Mutex<VecDeque<RequestHealthDiagnostic>>,
) -> Option<RequestHealthFinding> {
    if trace_id.is_empty() || input_tokens == 0 || !diagnostics_active() {
        return None;
    }

    let mut store = get_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let target_index = store
        .iter()
        .rposition(|diagnostic| diagnostic.trace_id.as_deref() == Some(trace_id))?;

    {
        let diagnostic = &mut store[target_index];
        let input_tokens = input_tokens as usize;
        let cached_input_tokens = (cache_read_tokens as usize).min(input_tokens);
        diagnostic.actual_input_tokens = Some(input_tokens);
        diagnostic.cached_input_tokens = Some(cached_input_tokens);
        diagnostic.fresh_input_tokens = Some(input_tokens.saturating_sub(cached_input_tokens));
        diagnostic.cache_hit_ratio = Some(cached_input_tokens as f64 / input_tokens as f64);
    }

    let target = &store[target_index];
    if target.app_type != "codex" || target.compaction_request || !target.session_client_provided {
        return None;
    }
    let target_session_id = target.session_id.clone();
    refresh_session_review_risk(&mut store, &target_session_id);
    let finding = session_review_risks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&target_session_id)
        .cloned();
    drop(store);

    finding
}

fn refresh_session_review_risk(
    diagnostics: &mut VecDeque<RequestHealthDiagnostic>,
    session_id: &str,
) {
    let finding = session_growth_finding(diagnostics, session_id, None);
    if let Some(current) = diagnostics
        .iter_mut()
        .rfind(|candidate| candidate.session_id == session_id)
    {
        current.anomaly = finding.clone();
    }

    let mut risks = session_review_risks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(finding) = finding {
        risks.insert(session_id.to_string(), finding);
    } else {
        risks.remove(session_id);
    }
}

fn session_growth_finding(
    diagnostics: &VecDeque<RequestHealthDiagnostic>,
    session_id: &str,
    threshold_bytes: Option<usize>,
) -> Option<RequestHealthFinding> {
    let recent = diagnostics
        .iter()
        .rev()
        .filter(|candidate| {
            candidate.session_id == session_id
                && candidate.app_type == "codex"
                && candidate.session_client_provided
        })
        .take(3)
        .collect::<Vec<_>>();
    sustained_growth_finding(&recent, threshold_bytes)
}

fn sustained_growth_finding(
    recent: &[&RequestHealthDiagnostic],
    threshold_bytes: Option<usize>,
) -> Option<RequestHealthFinding> {
    let [newest, middle, oldest] = recent else {
        return None;
    };
    // A healthy or compacted turn breaks the sequence; do not skip it and
    // re-arm a warning from older large requests.
    if recent.iter().any(|candidate| {
        candidate.compaction_request
            || candidate.optimized_bytes < threshold_bytes.unwrap_or(candidate.threshold_bytes)
            || candidate.media_dominated
    }) {
        return None;
    }

    let fresh_values = [
        oldest.fresh_input_tokens,
        middle.fresh_input_tokens,
        newest.fresh_input_tokens,
    ];
    let cache_stalled = recent
        .iter()
        .all(|candidate| candidate.cache_hit_ratio.unwrap_or_default() < 0.10);
    if let [Some(oldest), Some(middle), Some(newest)] = fresh_values {
        let fresh_input_growing = middle >= oldest.saturating_add(oldest / 20)
            && newest >= middle.saturating_add(middle / 20);
        if cache_stalled && fresh_input_growing {
            return Some(RequestHealthFinding {
                code: "sustained_uncached_input_growth".to_string(),
                severity: "warning".to_string(),
                count: 3,
                detail: format!(
                    "Three large Codex turns increased fresh input from {oldest} to {newest} tokens while cache hits stayed below 10%"
                ),
            });
        }
    }

    let oldest_bytes = oldest.optimized_bytes;
    let middle_bytes = middle.optimized_bytes;
    let newest_bytes = newest.optimized_bytes;
    let body_growing = middle_bytes >= oldest_bytes.saturating_add(oldest_bytes / 20)
        && newest_bytes >= middle_bytes.saturating_add(middle_bytes / 20);
    body_growing.then(|| RequestHealthFinding {
        code: "sustained_request_growth".to_string(),
        severity: "warning".to_string(),
        count: 3,
        detail: format!(
            "Three large finalized Codex request bodies increased from {oldest_bytes} to {newest_bytes} bytes before upstream dispatch"
        ),
    })
}

pub(crate) fn wire_body_hash(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn mark_blocked(trace_id: &str) {
    let mut store = diagnostics_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(diagnostic) = store
        .iter_mut()
        .rfind(|diagnostic| diagnostic.trace_id.as_deref() == Some(trace_id))
    {
        diagnostic.blocked = true;
        diagnostic.review_action = Some("blocked".to_string());
    }
}

pub(crate) fn mark_review_action_for_session(session_id: &str, action: &str) {
    let mut store = diagnostics_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(diagnostic) = store
        .iter_mut()
        .rev()
        .find(|diagnostic| diagnostic.session_id == session_id)
    {
        diagnostic.review_action = Some(action.to_string());
    }
}

#[cfg(any(target_os = "windows", test))]
fn payload_was_approved(
    trace_id: &str,
    session_id: &str,
    body_hash: &str,
    dispatch_hash: &str,
) -> bool {
    approved_payloads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|approved| {
            approved.trace_id == trace_id
                && approved.session_id == session_id
                && approved.body_hash == body_hash
                && approved.dispatch_hash == dispatch_hash
        })
}

#[cfg(any(target_os = "windows", test))]
fn remember_approved_payload(
    trace_id: &str,
    session_id: &str,
    body_hash: &str,
    dispatch_hash: &str,
) {
    let mut approved = approved_payloads()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if approved.len() == MAX_APPROVED_PAYLOADS {
        approved.pop_front();
    }
    approved.push_back(ApprovedPayload {
        trace_id: trace_id.to_string(),
        session_id: session_id.to_string(),
        body_hash: body_hash.to_string(),
        dispatch_hash: dispatch_hash.to_string(),
    });
}

#[cfg(any(target_os = "windows", test))]
fn resolve_pending_review(token: &str, body_hash: &str, decision: ReviewDecision) -> bool {
    let pending = {
        let mut reviews = pending_reviews()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = reviews
            .get(token)
            .is_some_and(|review| review.body_hash == body_hash);
        matches.then(|| reviews.remove(token)).flatten()
    };
    let Some(pending) = pending else {
        return false;
    };
    crate::codex_desktop::hide_codex_request_health_warning(token);
    if decision == ReviewDecision::ContinueOnce {
        remember_approved_payload(
            &pending.trace_id,
            &pending.session_id,
            &pending.body_hash,
            &pending.dispatch_hash,
        );
    }
    pending.sender.send(decision).is_ok()
}

/// Release any in-flight approval waits when the user disables Request Health
/// or its Windows notification channel. The request should continue once the
/// user has explicitly turned the gate off; stale injected warnings are hidden
/// by the caller that changes the setting.
pub(crate) fn cancel_pending_reviews() -> usize {
    #[cfg(any(target_os = "windows", test))]
    {
        cancel_reviews_in(pending_reviews())
    }
    #[cfg(not(any(target_os = "windows", test)))]
    {
        0
    }
}

#[cfg(any(target_os = "windows", test))]
fn cancel_reviews_in(reviews: &Mutex<HashMap<String, PendingReview>>) -> usize {
    let pending = {
        let mut reviews = reviews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reviews
            .drain()
            .map(|(_, review)| review)
            .collect::<Vec<_>>()
    };
    let count = pending.len();
    for review in pending {
        let _ = review.sender.send(ReviewDecision::ContinueOnce);
    }
    count
}

#[cfg(any(target_os = "windows", test))]
fn review_finding(
    config: &RequestHealthConfig,
    trace_id: &str,
    session_id: &str,
) -> Option<RequestHealthFinding> {
    let diagnostics = diagnostics_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let threshold_bytes = config.large_request_threshold_bytes.max(64 * 1024) as usize;
    let sustained_risk = session_growth_finding(&diagnostics, session_id, Some(threshold_bytes));
    let immediate_risk = || {
        diagnostics
            .iter()
            .rev()
            .find(|diagnostic| {
                diagnostic.trace_id.as_deref() == Some(trace_id)
                    && diagnostic.session_id == session_id
                    && diagnostic.app_type == "codex"
                    && diagnostic.session_client_provided
                    && !diagnostic.compaction_request
            })
            .filter(|diagnostic| {
                diagnostic.optimized_bytes >= threshold_bytes && !diagnostic.media_dominated
            })
            .map(|diagnostic| RequestHealthFinding {
                code: "oversized_request_preflight".to_string(),
                severity: "error".to_string(),
                count: 1,
                detail: format!(
                    "This request is {:.1} KB, above the configured {:.1} KB threshold",
                    diagnostic.optimized_bytes as f64 / 1024.0,
                    threshold_bytes as f64 / 1024.0
                ),
            })
    };
    match config.review_mode {
        RequestHealthReviewMode::Off => None,
        RequestHealthReviewMode::FirstLargeRequest => immediate_risk().or(sustained_risk),
        RequestHealthReviewMode::SustainedGrowth => sustained_risk,
    }
}

#[cfg(any(target_os = "windows", test))]
enum ReviewRegistration {
    Skipped(PreflightReviewOutcome),
    Waiting(RequestHealthConfig),
}

#[cfg(any(target_os = "windows", test))]
fn register_pending_review(
    reviews: &Mutex<HashMap<String, PendingReview>>,
    token: &str,
    review: PendingReview,
    read_config: impl FnOnce() -> RequestHealthConfig,
    show_review: impl FnOnce(&RequestHealthConfig) -> Result<Option<PreflightReviewOutcome>, String>,
    cleanup_failed_review: impl FnOnce(),
) -> Result<ReviewRegistration, String> {
    let mut reviews = reviews
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reviews.insert(token.to_string(), review);
    // Settings writers release their write lock before cancelling reviews.
    // Keep registration, the canonical recheck, and display in one critical
    // section so a concurrent disable cannot miss a newly registered waiter.
    let config = read_config();
    let outcome = if crate::settings::request_health_windows_notifications_active(&config) {
        show_review(&config)
    } else {
        Ok(Some(PreflightReviewOutcome::ContinueOnce))
    };
    match outcome {
        Ok(None) => Ok(ReviewRegistration::Waiting(config)),
        Ok(Some(outcome)) => {
            reviews.remove(token);
            Ok(ReviewRegistration::Skipped(outcome))
        }
        Err(error) => {
            reviews.remove(token);
            drop(reviews);
            cleanup_failed_review();
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn review_before_upstream(
    _inspected_config: &RequestHealthConfig,
    trace_id: &str,
    session_id: &str,
    session_client_provided: bool,
    model: &str,
    payload: &FinalizedRequestPayload,
    dispatch_scope: &str,
    compaction_request: bool,
) -> Result<PreflightReviewOutcome, String> {
    review_before_upstream_with_config(
        || crate::settings::get_settings().request_health,
        trace_id,
        session_id,
        session_client_provided,
        model,
        payload,
        dispatch_scope,
        compaction_request,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn review_before_upstream_with_config(
    read_config: impl Fn() -> RequestHealthConfig,
    trace_id: &str,
    session_id: &str,
    session_client_provided: bool,
    model: &str,
    payload: &FinalizedRequestPayload,
    dispatch_scope: &str,
    compaction_request: bool,
) -> Result<PreflightReviewOutcome, String> {
    // The handoff summary is an intentional second turn over the same large
    // source context. Re-running it through the oversized-request gate would
    // recursively block the handoff that is supposed to recover the session.
    if is_active_manual_summary_request(session_id, payload.transformed_json()) {
        return Ok(PreflightReviewOutcome::NotRequired);
    }

    let config = read_config();
    if !config.enabled
        || config.review_mode == RequestHealthReviewMode::Off
        || trace_id.is_empty()
        || session_id.is_empty()
        || !session_client_provided
        || compaction_request
        || payload.transformed_json().is_empty()
    {
        return Ok(PreflightReviewOutcome::NotRequired);
    }

    if summary_handoff_active(session_id) {
        return Err("Request blocked while the session summary handoff is in progress".to_string());
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (model, dispatch_scope);
        Ok(PreflightReviewOutcome::NotRequired)
    }

    #[cfg(target_os = "windows")]
    {
        let body_hash = payload.wire_hash();
        let dispatch_hash = wire_body_hash(dispatch_scope.as_bytes());
        let token = uuid::Uuid::new_v4().simple().to_string();
        let (sender, receiver) = oneshot::channel();
        let registration = register_pending_review(
            pending_reviews(),
            &token,
            PendingReview {
                trace_id: trace_id.to_string(),
                session_id: session_id.to_string(),
                body_hash: body_hash.to_owned(),
                dispatch_hash: dispatch_hash.clone(),
                sender,
            },
            read_config,
            |current_config| {
                let Some(risk) = review_finding(current_config, trace_id, session_id) else {
                    return Ok(Some(PreflightReviewOutcome::NotRequired));
                };
                if payload_was_approved(trace_id, session_id, body_hash, &dispatch_hash) {
                    return Ok(Some(PreflightReviewOutcome::ContinueOnce));
                }
                let diagnostic = diagnostics_store()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .rev()
                    .find(|diagnostic| diagnostic.trace_id.as_deref() == Some(trace_id))
                    .cloned();

                show_windows_review_notification(
                    &token,
                    body_hash,
                    model,
                    payload.wire_len(),
                    &risk,
                    current_config.review_timeout_seconds,
                    current_config.summarize_and_restart_enabled,
                    diagnostic.as_ref(),
                )
                .map_err(|error| format!("Windows Request Health notification failed: {error}"))?;
                Ok(None)
            },
            || crate::codex_desktop::hide_codex_request_health_warning(&token),
        )?;
        let config = match registration {
            ReviewRegistration::Skipped(outcome) => return Ok(outcome),
            ReviewRegistration::Waiting(config) => config,
        };
        let _guard = PendingReviewGuard {
            token: token.clone(),
            body_hash: body_hash.to_owned(),
        };

        let timeout_seconds = u64::from(config.review_timeout_seconds)
            .clamp(MIN_REVIEW_TIMEOUT_SECONDS, MAX_REVIEW_TIMEOUT_SECONDS);
        match tokio::time::timeout(Duration::from_secs(timeout_seconds), receiver).await {
            Ok(Ok(ReviewDecision::ContinueOnce)) => {
                if let Some(diagnostic) = diagnostics_store()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter_mut()
                    .rev()
                    .find(|diagnostic| diagnostic.trace_id.as_deref() == Some(trace_id))
                {
                    diagnostic.blocked = false;
                    diagnostic.review_action = Some("continued".to_string());
                }
                Ok(PreflightReviewOutcome::ContinueOnce)
            }
            Ok(Ok(ReviewDecision::SummarizeAndRestart)) => {
                Ok(PreflightReviewOutcome::SummarizeAndRestart)
            }
            Ok(Ok(ReviewDecision::Block)) => {
                Err("Request blocked from the Windows Request Health notification".to_string())
            }
            Ok(Err(_)) => Err("Request Health review channel closed before approval".to_string()),
            Err(_) => Err(format!(
                "Request Health review timed out after {timeout_seconds} seconds"
            )),
        }
    }
}

fn is_manual_summary_request(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    text.contains(crate::codex_desktop::MANUAL_SUMMARY_REQUEST_MARKER)
        && text.contains(crate::codex_desktop::MANUAL_SUMMARY_REQUEST_INSTRUCTION)
}

fn is_active_manual_summary_request(session_id: &str, body: &[u8]) -> bool {
    summary_handoff_active(session_id) && is_manual_summary_request(body)
}

#[cfg(target_os = "windows")]
const REQUEST_HEALTH_NOTIFICATION_APP_ID: &str = "com.ccswitchmulti.desktop";

#[cfg(target_os = "windows")]
fn ensure_windows_notification_identity() -> Result<(), String> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let (identity, _) = current_user
        .create_subkey(format!(
            r"Software\Classes\AppUserModelId\{REQUEST_HEALTH_NOTIFICATION_APP_ID}"
        ))
        .map_err(|error| error.to_string())?;
    identity
        .set_value("DisplayName", &"CCSwitchMulti")
        .map_err(|error| error.to_string())?;
    if let Ok(executable) = std::env::current_exe() {
        let icon_uri = executable.to_string_lossy().to_string();
        let _ = identity.set_value("IconUri", &icon_uri);
    }
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn show_windows_review_notification(
    token: &str,
    body_hash: &str,
    model: &str,
    body_bytes: usize,
    risk: &RequestHealthFinding,
    timeout_seconds: u32,
    summarize_and_restart_enabled: bool,
    diagnostic: Option<&RequestHealthDiagnostic>,
) -> Result<(), String> {
    use tauri_winrt_notification::{Scenario, Toast};

    ensure_windows_notification_identity()?;

    let language = crate::settings::get_settings()
        .language
        .unwrap_or_else(|| "en".to_string());
    let strings = NativeReviewStrings::for_language(&language);
    let continue_action = format!("continue|{token}|{body_hash}");
    let block_action = format!("block|{token}|{body_hash}");
    let summarize_action = format!("summarize|{token}|{body_hash}");
    let dont_remind_action = format!("dont_remind|{token}|{body_hash}");
    let activated_token = token.to_string();
    let activated_hash = body_hash.to_string();
    let expected_continue = continue_action.clone();
    let expected_block = block_action.clone();
    let expected_summarize = summarize_action.clone();
    let expected_dont_remind = dont_remind_action.clone();
    let dismissed_token = token.to_string();
    let dismissed_hash = body_hash.to_string();
    let model = truncate_for_notification(model, 80);
    let detail = format!(
        "{} ({:.1} KB, {}s)",
        truncate_for_notification(&risk.detail, 150),
        body_bytes as f64 / 1024.0,
        u64::from(timeout_seconds).clamp(MIN_REVIEW_TIMEOUT_SECONDS, MAX_REVIEW_TIMEOUT_SECONDS)
    );
    let composition = diagnostic
        .map(|value| {
            let dominant = value.dominant_category.as_deref().unwrap_or("request");
            let dominant_bytes = value.breakdown.first().map(|row| row.bytes).unwrap_or(0);
            let share = dominant_bytes as f64 / value.optimized_bytes.max(1) as f64 * 100.0;
            let action = match value.recommended_action.as_str() {
                "continue_once" => "image-heavy; continue is recommended",
                "summarize_and_restart" => "history growth; summarize is recommended",
                _ => "inspect before continuing",
            };
            format!("{dominant} {share:.0}% ({}) · {action}", value.media_items)
        })
        .unwrap_or_default();
    let detail_line = format!("{detail} {composition}").trim().to_string();
    crate::codex_desktop::show_codex_request_health_warning(
        crate::codex_desktop::CodexRequestHealthWarning {
            token: token.to_string(),
            title: strings.title.to_string(),
            detail: format!("{}: {model} · {detail_line}", strings.model),
            instruction: strings.codex_warning_instruction.to_string(),
            expires_at_ms: current_time_millis().saturating_add(
                u64::from(timeout_seconds)
                    .clamp(MIN_REVIEW_TIMEOUT_SECONDS, MAX_REVIEW_TIMEOUT_SECONDS)
                    .saturating_mul(1_000)
                    .saturating_add(5_000),
            ),
        },
    );

    let toast = Toast::new(REQUEST_HEALTH_NOTIFICATION_APP_ID)
        .title(strings.title)
        .text1(&format!("{}: {model}", strings.model))
        .text2(&detail_line)
        .scenario(Scenario::Reminder)
        .on_activated(move |action| {
            let decision = match action.as_deref() {
                Some(value) if value == expected_continue => ReviewDecision::ContinueOnce,
                Some(value) if value == expected_block => ReviewDecision::Block,
                Some(value) if value == expected_summarize => ReviewDecision::SummarizeAndRestart,
                Some(value) if value == expected_dont_remind => {
                    if let Err(error) =
                        crate::settings::snooze_request_health_windows_notifications()
                    {
                        let reason = error.to_string();
                        log::error!(
                            "[RequestHealth] Failed to disable Windows approval reminders: {reason}"
                        );
                        super::codex_router_log::append_event(
                            "request_health_notification_preference_save_failed",
                            &[("reason", reason.clone())],
                        );
                        if let Err(notification_error) =
                            show_notification_preference_save_failure(&reason)
                        {
                            log::warn!(
                                "[RequestHealth] Failed to show notification preference error: {notification_error}"
                            );
                        }
                    }
                    ReviewDecision::ContinueOnce
                }
                _ => ReviewDecision::Block,
            };
            let _ = resolve_pending_review(&activated_token, &activated_hash, decision);
            Ok(())
        })
        .add_button(strings.continue_once, &continue_action)
        .add_button(strings.block, &block_action)
        .add_button(strings.dont_remind, &dont_remind_action);
    let toast = if summarize_and_restart_enabled {
        toast.add_button(strings.summarize_and_restart, &summarize_action)
    } else {
        toast
    };
    toast
        .on_dismissed(move |_| {
            let _ =
                resolve_pending_review(&dismissed_token, &dismissed_hash, ReviewDecision::Block);
            Ok(())
        })
        .show()
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn show_notification_preference_save_failure(error: &str) -> Result<(), String> {
    use tauri_winrt_notification::{Scenario, Toast};

    ensure_windows_notification_identity()?;
    let language = crate::settings::get_settings()
        .language
        .unwrap_or_else(|| "en".to_string());
    let strings = NativeReviewStrings::for_language(&language);
    Toast::new(REQUEST_HEALTH_NOTIFICATION_APP_ID)
        .title(strings.preference_save_failed)
        .text1(strings.preference_still_enabled)
        .text2(&truncate_for_notification(error, 180))
        .scenario(Scenario::Reminder)
        .show()
        .map_err(|notification_error| notification_error.to_string())
}

#[cfg(target_os = "windows")]
pub(crate) fn notify_summarize_restart_result(
    session_id: &str,
    new_session_id: Option<&str>,
    error: Option<&str>,
) {
    if let Err(notification_error) =
        show_summarize_restart_result_notification(session_id, new_session_id, error)
    {
        log::warn!(
            "[RequestHealth] Summary handoff result notification failed for {}: {}",
            session_id,
            notification_error
        );
        super::codex_router_log::append_event(
            "request_health_summarize_restart_notification_failed",
            &[
                ("session", session_id.to_string()),
                ("reason", notification_error),
            ],
        );
    }
}

#[cfg(target_os = "windows")]
fn show_summarize_restart_result_notification(
    session_id: &str,
    new_session_id: Option<&str>,
    error: Option<&str>,
) -> Result<(), String> {
    use tauri_winrt_notification::{Scenario, Toast};

    ensure_windows_notification_identity()?;
    let language = crate::settings::get_settings()
        .language
        .unwrap_or_else(|| "en".to_string());
    let strings = NativeReviewStrings::for_language(&language);
    let (title, detail) = match (new_session_id, error) {
        (Some(new_session), _) => (
            strings.summary_complete,
            format!(
                "{}: {}",
                strings.fresh_session,
                truncate_for_notification(new_session, 80)
            ),
        ),
        (_, Some(reason)) => (
            strings.summary_failed,
            format!(
                "{} {}",
                strings.no_fresh_session,
                truncate_for_notification(reason, 180)
            ),
        ),
        _ => (strings.summary_failed, strings.no_session_id.to_string()),
    };
    let source = format!(
        "{}: {}",
        strings.source_session,
        truncate_for_notification(session_id, 80)
    );
    Toast::new(REQUEST_HEALTH_NOTIFICATION_APP_ID)
        .title(title)
        .text1(&detail)
        .text2(&source)
        .scenario(Scenario::Reminder)
        .show()
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
struct NativeReviewStrings {
    title: &'static str,
    model: &'static str,
    continue_once: &'static str,
    block: &'static str,
    summarize_and_restart: &'static str,
    dont_remind: &'static str,
    codex_warning_instruction: &'static str,
    preference_save_failed: &'static str,
    preference_still_enabled: &'static str,
    summary_complete: &'static str,
    summary_failed: &'static str,
    fresh_session: &'static str,
    no_fresh_session: &'static str,
    no_session_id: &'static str,
    source_session: &'static str,
}

#[cfg(target_os = "windows")]
impl NativeReviewStrings {
    fn for_language(language: &str) -> Self {
        match language {
            "zh" | "zh-CN" => Self {
                title: "请求已暂停，等待确认",
                model: "模型",
                continue_once: "仅继续这一次",
                block: "阻止",
                summarize_and_restart: "总结并开始新会话",
                dont_remind: "不再提醒（继续）",
                codex_warning_instruction: "请在 Windows 通知中选择继续、阻止或总结并开始新会话。",
                preference_save_failed: "无法保存提醒设置",
                preference_still_enabled: "当前请求将继续，但 Windows 审批提醒仍保持启用。",
                summary_complete: "总结移交已完成",
                summary_failed: "总结并开始新会话失败",
                fresh_session: "Codex 已将手动总结移交到新会话",
                no_fresh_session: "未创建新会话。",
                no_session_id: "Codex 未返回新会话 ID。",
                source_session: "来源会话",
            },
            "zh-TW" => Self {
                title: "請求已暫停，等待確認",
                model: "模型",
                continue_once: "僅繼續這一次",
                block: "封鎖",
                summarize_and_restart: "摘要並開始新工作階段",
                dont_remind: "不再提醒（繼續）",
                codex_warning_instruction:
                    "請在 Windows 通知中選擇繼續、封鎖或摘要並開始新工作階段。",
                preference_save_failed: "無法儲存提醒設定",
                preference_still_enabled: "目前的請求將繼續，但 Windows 核准提醒仍保持啟用。",
                summary_complete: "摘要移交已完成",
                summary_failed: "摘要並開始新工作階段失敗",
                fresh_session: "Codex 已將手動摘要移交到新工作階段",
                no_fresh_session: "未建立新工作階段。",
                no_session_id: "Codex 未傳回新工作階段 ID。",
                source_session: "來源工作階段",
            },
            "ja" => Self {
                title: "リクエストを一時停止しました",
                model: "モデル",
                continue_once: "今回のみ続行",
                block: "ブロック",
                summarize_and_restart: "要約して新しいセッション",
                dont_remind: "今後通知しない（続行）",
                codex_warning_instruction:
                    "Windows 通知で続行、ブロック、または要約して新しいセッションを選択してください。",
                preference_save_failed: "通知設定を保存できませんでした",
                preference_still_enabled:
                    "現在のリクエストは続行しますが、Windows 承認通知は有効なままです。",
                summary_complete: "要約の引き継ぎが完了しました",
                summary_failed: "要約と新規セッションの作成に失敗しました",
                fresh_session: "Codex が手動要約を新しいセッションに引き継ぎました",
                no_fresh_session: "新しいセッションは作成されませんでした。",
                no_session_id: "Codex から新しいセッション ID が返されませんでした。",
                source_session: "元のセッション",
            },
            _ => Self {
                title: "Request paused for approval",
                model: "Model",
                continue_once: "Continue once",
                block: "Block",
                summarize_and_restart: "Summarize + new session",
                dont_remind: "Don't remind me (continue)",
                codex_warning_instruction:
                    "Choose Continue, Block, or Summarize + new session in the Windows notification.",
                preference_save_failed: "Could not save reminder preference",
                preference_still_enabled:
                    "This request will continue, but Windows approval reminders remain enabled.",
                summary_complete: "Summary handoff complete",
                summary_failed: "Summary + new session failed",
                fresh_session: "Codex transferred the manual summary to a fresh session",
                no_fresh_session: "No fresh session was created.",
                no_session_id: "Codex did not return a new session id.",
                source_session: "Source session",
            },
        }
    }
}

#[cfg(target_os = "windows")]
fn truncate_for_notification(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[derive(Clone, Copy, Default)]
struct ItemMeasurement {
    bytes: usize,
    media_bytes: usize,
}

#[derive(Default)]
struct RemovedTransportMetadata {
    bytes: usize,
    items: HashMap<&'static str, HashMap<usize, ItemMeasurement>>,
}

struct CountingWriter<'a, W> {
    inner: W,
    position: &'a Cell<usize>,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.position.set(self.position.get() + written);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Measure image objects while emitting their JSON, including the original
/// contribution of metadata removed from the containing conversation item.
struct MeasuredJsonValue<'a> {
    value: &'a Value,
    position: &'a Cell<usize>,
    media_bytes: &'a Cell<usize>,
    removed: ItemMeasurement,
}

impl Serialize for MeasuredJsonValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let start = self.position.get();
        let media_before = self.media_bytes.get();
        match self.value {
            Value::Object(fields) => {
                let image_object = fields
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| matches!(kind, "image" | "input_image" | "image_url"))
                    || fields
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.starts_with("image/"));
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(
                        key,
                        &Self {
                            value,
                            position: self.position,
                            media_bytes: self.media_bytes,
                            removed: ItemMeasurement::default(),
                        },
                    )?;
                }
                let result = map.end()?;
                let nested_media = self.media_bytes.get() - media_before + self.removed.media_bytes;
                let original_media = if image_object && nested_media == 0 {
                    self.position.get() - start + self.removed.bytes
                } else {
                    nested_media
                };
                self.media_bytes.set(media_before + original_media);
                Ok(result)
            }
            Value::Array(items) => {
                let mut sequence = serializer.serialize_seq(Some(items.len()))?;
                for value in items {
                    sequence.serialize_element(&Self {
                        value,
                        position: self.position,
                        media_bytes: self.media_bytes,
                        removed: ItemMeasurement::default(),
                    })?;
                }
                sequence.end()
            }
            Value::String(text) => {
                let result = text.serialize(serializer)?;
                if text.starts_with("data:image/") && text.contains(";base64,") {
                    self.media_bytes.set(self.media_bytes.get() + text.len());
                }
                Ok(result)
            }
            value => value.serialize(serializer),
        }
    }
}

struct MeasuredConversationItem<'a> {
    value: &'a Value,
    removed: ItemMeasurement,
    position: &'a Cell<usize>,
    measurements: &'a RefCell<Vec<ItemMeasurement>>,
}

impl Serialize for MeasuredConversationItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let start = self.position.get();
        let media_bytes = Cell::new(0);
        let result = MeasuredJsonValue {
            value: self.value,
            position: self.position,
            media_bytes: &media_bytes,
            removed: self.removed,
        }
        .serialize(serializer)?;
        self.measurements.borrow_mut().push(ItemMeasurement {
            bytes: self.position.get() - start + self.removed.bytes,
            media_bytes: media_bytes.get(),
        });
        Ok(result)
    }
}

struct MeasuredConversationItems<'a> {
    items: &'a [Value],
    removed: Option<&'a HashMap<usize, ItemMeasurement>>,
    position: &'a Cell<usize>,
    measurements: &'a RefCell<Vec<ItemMeasurement>>,
}

impl Serialize for MeasuredConversationItems<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.items.len()))?;
        for (index, value) in self.items.iter().enumerate() {
            let removed = self
                .removed
                .and_then(|items| items.get(&index))
                .copied()
                .unwrap_or_default();
            sequence.serialize_element(&MeasuredConversationItem {
                value,
                removed,
                position: self.position,
                measurements: self.measurements,
            })?;
        }
        sequence.end()
    }
}

struct MeasuredRequestJson<'a> {
    body: &'a Value,
    removed: &'a RemovedTransportMetadata,
    position: &'a Cell<usize>,
    measurements: &'a RefCell<Vec<ItemMeasurement>>,
}

impl Serialize for MeasuredRequestJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(fields) = self.body.as_object() else {
            return self.body.serialize(serializer);
        };
        let collection = ["input", "messages", "contents"]
            .into_iter()
            .find(|key| fields.get(*key).is_some_and(Value::is_array));
        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (key, value) in fields {
            if Some(key.as_str()) == collection {
                if let Some(items) = value.as_array() {
                    map.serialize_entry(
                        key,
                        &MeasuredConversationItems {
                            items,
                            removed: self.removed.items.get(key.as_str()),
                            position: self.position,
                            measurements: self.measurements,
                        },
                    )?;
                }
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn serialize_measured_request_json(
    body: &Value,
    removed: &RemovedTransportMetadata,
) -> serde_json::Result<(Vec<u8>, Vec<ItemMeasurement>)> {
    #[cfg(test)]
    REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(count.get() + 1));
    let position = Cell::new(0);
    let measurements = RefCell::new(Vec::new());
    let mut writer = CountingWriter {
        inner: Vec::new(),
        position: &position,
    };
    serde_json::to_writer(
        &mut writer,
        &MeasuredRequestJson {
            body,
            removed,
            position: &position,
            measurements: &measurements,
        },
    )?;
    #[cfg(test)]
    REQUEST_JSON_BYTES.with(|count| count.set(count.get() + position.get()));
    Ok((writer.inner, measurements.into_inner()))
}

fn measure_removed_metadata(value: &Value) -> serde_json::Result<ItemMeasurement> {
    #[cfg(test)]
    DIAGNOSTIC_SIZE_MEASUREMENTS.with(|count| count.set(count.get() + 1));
    let position = Cell::new(0);
    let media_bytes = Cell::new(0);
    let mut writer = CountingWriter {
        inner: io::sink(),
        position: &position,
    };
    serde_json::to_writer(
        &mut writer,
        &MeasuredJsonValue {
            value,
            position: &position,
            media_bytes: &media_bytes,
            removed: ItemMeasurement::default(),
        },
    )?;
    #[cfg(test)]
    DIAGNOSTIC_MEASUREMENT_BYTES.with(|count| count.set(count.get() + position.get()));
    Ok(ItemMeasurement {
        bytes: position.get(),
        media_bytes: media_bytes.get(),
    })
}

fn analyze_conversation_items(
    body: &Value,
    measurements: &[ItemMeasurement],
    analysis: &mut Analysis,
) {
    let Some(object) = body.as_object() else {
        return;
    };
    let items = ["input", "messages", "contents"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(Value::as_array));
    let Some(items) = items else {
        return;
    };

    for (item, measurement) in items.iter().zip(measurements) {
        let bytes = measurement.bytes;
        let category = item_category(item);
        analysis.item_count += 1;
        let media_bytes = measurement.media_bytes;
        if media_bytes > 0 {
            analysis.media_items += 1;
            analysis.media_bytes += media_bytes;
        }
        let entry = analysis.breakdown.entry(category.clone()).or_default();
        entry.0 += 1;
        entry.1 += bytes;
        if bytes > analysis.largest_item_bytes {
            analysis.largest_item_bytes = bytes;
            analysis.largest_item_category = Some(category);
        }

        let Some(object) = item.as_object() else {
            continue;
        };
        let item_type = object.get("type").and_then(Value::as_str).unwrap_or("");
        if is_call_type(item_type) {
            if let Some(call_id) = tool_call_correlation_id(item_type, object) {
                if !analysis.calls.insert(call_id.to_string()) {
                    analysis.duplicate_calls += 1;
                }
            }
        } else if is_output_type(item_type) {
            if let Some(call_id) = tool_call_correlation_id(item_type, object) {
                analysis.outputs.push(call_id.to_string());
            }
        }
    }
}

fn diagnostic_endpoint(endpoint: &str) -> String {
    if let Ok(url) = url::Url::parse(endpoint) {
        return url.path().to_string();
    }
    endpoint
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string()
}

fn item_category(item: &Value) -> String {
    let Some(object) = item.as_object() else {
        return "scalar".to_string();
    };
    if let Some(item_type) = object.get("type").and_then(Value::as_str) {
        if !item_type.is_empty() {
            // Extension values are arbitrary request data, not safe diagnostic
            // labels. Keep the wire payload untouched and project a fixed label.
            return if super::providers::responses_contract::is_known_input_type(item_type)
                || matches!(
                    item_type,
                    "tool_use"
                        | "tool_result"
                        | "thinking"
                        | "redacted_thinking"
                        | "text"
                        | "image"
                ) {
                item_type.to_string()
            } else {
                "extension".to_string()
            };
        }
    }
    object
        .get("role")
        .and_then(Value::as_str)
        .map(|role| match role {
            "user" | "assistant" | "system" | "developer" | "tool" | "function" | "model" => {
                format!("message:{role}")
            }
            _ => "message:unknown".to_string(),
        })
        .unwrap_or_else(|| "object".to_string())
}

fn tool_call_correlation_id<'a>(
    item_type: &str,
    object: &'a Map<String, Value>,
) -> Option<&'a str> {
    let keys = if item_type == "mcp_call" {
        ["id", "call_id", "tool_call_id"]
    } else {
        ["call_id", "tool_call_id", ""]
    };
    keys.into_iter().find_map(|key| {
        if key.is_empty() {
            return None;
        }
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    })
}

fn is_call_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "function_call"
            | "custom_tool_call"
            | "mcp_tool_call"
            | "tool_search_call"
            | "apply_patch_call"
            | "clock_call"
            | "local_shell_call"
            | "shell_call"
            | "program"
            | "mcp_call"
            | "video_metadata_call"
            | "video_read_call"
            | "computer_call"
    )
}

fn is_output_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "function_call_output"
            | "custom_tool_call_output"
            | "mcp_tool_call_output"
            | "tool_search_output"
            | "apply_patch_call_output"
            | "clock_call_output"
            | "local_shell_call_output"
            | "shell_call_output"
            | "program_output"
            | "video_metadata_call_output"
            | "video_read_call_output"
            | "computer_call_output"
    )
}

fn remove_safe_transport_metadata(
    body: &mut Value,
) -> serde_json::Result<RemovedTransportMetadata> {
    const METADATA_FIELD: &str = "internal_chat_message_metadata_passthrough";
    let mut removed = RemovedTransportMetadata::default();
    for key in ["input", "messages", "contents"] {
        let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for (index, item) in items.iter_mut().enumerate() {
            let Some(object) = item.as_object_mut() else {
                continue;
            };
            let is_transport_envelope = match object.get("type").and_then(Value::as_str) {
                Some("message") => true,
                Some("reasoning") if key == "input" => true,
                None => matches!(
                    object.get("role").and_then(Value::as_str),
                    Some(
                        "user"
                            | "assistant"
                            | "system"
                            | "developer"
                            | "tool"
                            | "function"
                            | "model"
                    )
                ),
                _ => false,
            };
            if is_transport_envelope {
                if let Some(metadata) = object.remove(METADATA_FIELD) {
                    // The compact JSON entry contains the literal ASCII field
                    // name, two quotes, a colon, and a comma if a field remains.
                    let measurement = measure_removed_metadata(&metadata)?;
                    let measurement = ItemMeasurement {
                        bytes: METADATA_FIELD.len()
                            + 3
                            + usize::from(!object.is_empty())
                            + measurement.bytes,
                        media_bytes: measurement.media_bytes,
                    };
                    removed.bytes += measurement.bytes;
                    removed
                        .items
                        .entry(key)
                        .or_default()
                        .insert(index, measurement);
                }
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn enabled_config() -> RequestHealthConfig {
        RequestHealthConfig {
            enabled: true,
            ..RequestHealthConfig::default()
        }
    }

    fn context() -> RequestHealthContext<'static> {
        RequestHealthContext {
            trace_id: Some("trace-1"),
            session_id: "session-1",
            app_type: "codex",
            provider_id: "provider-1",
            provider_name: "Provider One",
            model: "model-1",
            endpoint: "/responses",
            wire_responses: true,
            client_request_bytes: 0,
            compaction_request: false,
            session_client_provided: true,
        }
    }

    fn inspect_and_optimize(
        body: &mut Value,
        config: &RequestHealthConfig,
        context: RequestHealthContext<'_>,
    ) -> Option<RequestHealthDiagnostic> {
        inspect_and_serialize(body, config, context)
            .expect("serialize inspected request")
            .map(|(diagnostic, _)| diagnostic)
    }

    fn record_usage_for_config(
        config: &RequestHealthConfig,
        trace_id: &str,
        input_tokens: u32,
        cache_read_tokens: u32,
    ) -> Option<RequestHealthFinding> {
        record_usage_using(
            trace_id,
            input_tokens,
            cache_read_tokens,
            || crate::settings::request_health_diagnostics_active(config),
            diagnostics_store,
        )
    }

    #[test]
    fn disabled_diagnostics_skip_serialization_item_analysis_and_optimization() {
        let original = json!({"input": [{
            "type": "message", "role": "user", "content": "x".repeat(1024 * 1024),
            "internal_chat_message_metadata_passthrough": {"fixture": true}
        }]});
        let mut body = original.clone();
        let config = RequestHealthConfig::default();
        REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(0));
        DIAGNOSTIC_SIZE_MEASUREMENTS.with(|count| count.set(0));
        assert!(inspect_and_serialize(&mut body, &config, context())
            .unwrap()
            .is_none());
        REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 0));
        DIAGNOSTIC_SIZE_MEASUREMENTS.with(|count| assert_eq!(count.get(), 0));
        assert_eq!(body, original);

        let trace_id = "response-usage-opt-in-retained";
        let mut fixture_context = context();
        fixture_context.trace_id = Some(trace_id);
        fixture_context.session_id = trace_id;
        fixture_context.session_client_provided = false;
        let enabled = RequestHealthConfig {
            enabled: true,
            optimization_mode: RequestOptimizationMode::Off,
            review_mode: RequestHealthReviewMode::Off,
            windows_notifications_enabled: false,
            ..config.clone()
        };
        let diagnostic =
            inspect_and_optimize(&mut json!({"input": "fixture"}), &enabled, fixture_context)
                .expect("diagnostics enabled with review and optimization off");

        for retained in [1, MAX_DIAGNOSTICS] {
            let store = Mutex::new(VecDeque::from_iter((0..retained).map(|index| {
                let mut entry = diagnostic.clone();
                if index != 0 {
                    entry.trace_id = Some(format!("response-usage-opt-in-peer-{index}"));
                }
                entry
            })));
            let store_accesses = Cell::new(0);
            for _ in 0..8 {
                for trace in ["response-usage-opt-in-miss", trace_id] {
                    assert!(record_usage_using(
                        trace,
                        24,
                        6,
                        || crate::settings::request_health_diagnostics_active(&config),
                        || {
                            store_accesses.set(store_accesses.get() + 1);
                            &store
                        },
                    )
                    .is_none());
                }
            }
            assert_eq!(
                store_accesses.get(),
                0,
                "disabled usage never searches history"
            );
            assert_eq!(store.lock().unwrap()[0].actual_input_tokens, None);

            assert!(record_usage_using(
                trace_id,
                24,
                6,
                || crate::settings::request_health_diagnostics_active(&enabled),
                || {
                    store_accesses.set(store_accesses.get() + 1);
                    &store
                },
            )
            .is_none());
            assert_eq!(store_accesses.get(), 1);
            let store = store.lock().unwrap();
            assert_eq!(store.len(), retained);
            assert_eq!(store[0].actual_input_tokens, Some(24));
            assert_eq!(store[0].cached_input_tokens, Some(6));
            assert_eq!(store[0].fresh_input_tokens, Some(18));
            assert_eq!(store[0].cache_hit_ratio, Some(0.25));
        }
    }

    #[test]
    fn diagnostic_sizes_share_the_emitted_json_traversal() {
        fn reference_media_bytes(value: &Value) -> usize {
            match value {
                Value::Object(fields) => {
                    let nested = fields.values().map(reference_media_bytes).sum::<usize>();
                    let image = fields
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| matches!(kind, "image" | "input_image" | "image_url"))
                        || fields
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind.starts_with("image/"));
                    if image && nested == 0 {
                        serde_json::to_vec(value).unwrap().len()
                    } else {
                        nested
                    }
                }
                Value::Array(items) => items.iter().map(reference_media_bytes).sum(),
                Value::String(text)
                    if text.starts_with("data:image/") && text.contains(";base64,") =>
                {
                    text.len()
                }
                _ => 0,
            }
        }

        for collection in ["input", "messages", "contents"] {
            for history_bytes in [1024, 1024 * 1024] {
                let items = json!([
                    {"type": "message", "role": "user", "mimeType": "image/png",
                        "content": "escaped \"\n café ".repeat(history_bytes / 16),
                        "internal_chat_message_metadata_passthrough": {
                            "fixture": "data:image/png;base64,fixture", "text": "m".repeat(history_bytes)
                        }
                    },
                    {"type": "image_url", "image_url": {"url": "https://fixture.invalid/image\n\""}},
                    {"type": "message", "role": "assistant", "mimeType": "image/png",
                        "internal_chat_message_metadata_passthrough": {"fixture": true}},
                    {"type": "message", "role": "user", "content": [
                        {"type": "input_image", "image_url": "data:image/png;base64,fixture"},
                        {"type": "input_text", "text": "fixture"}]},
                    null,
                    42
                ]);
                let item_list = items.as_array().unwrap();
                let expected_sizes = item_list
                    .iter()
                    .map(|item| serde_json::to_vec(item).unwrap().len())
                    .collect::<Vec<_>>();
                let expected_media = item_list
                    .iter()
                    .map(reference_media_bytes)
                    .collect::<Vec<_>>();
                let mut expected_breakdown = HashMap::<String, (usize, usize)>::new();
                for (item, bytes) in item_list.iter().zip(&expected_sizes) {
                    let entry = expected_breakdown.entry(item_category(item)).or_default();
                    entry.0 += 1;
                    entry.1 += bytes;
                }
                let mut original = json!({"model":"fixture-model", "tools": [{"type":"function", "name":"fixture", "description":"t".repeat(history_bytes)}]});
                original[collection] = items;
                let original_bytes = serde_json::to_vec(&original).unwrap().len();
                for mode in [
                    RequestOptimizationMode::Off,
                    RequestOptimizationMode::Diagnose,
                    RequestOptimizationMode::Safe,
                ] {
                    let mut body = original.clone();
                    let expected_metadata_bytes = if mode == RequestOptimizationMode::Safe {
                        original[collection]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|item| {
                                item.get("internal_chat_message_metadata_passthrough")
                            })
                            .map(|metadata| serde_json::to_vec(metadata).unwrap().len())
                            .sum()
                    } else {
                        0
                    };
                    REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(0));
                    REQUEST_JSON_BYTES.with(|count| count.set(0));
                    DIAGNOSTIC_MEASUREMENT_BYTES.with(|count| count.set(0));
                    let (diagnostic, bytes) = prepare_request_json(
                        &http::Method::POST,
                        &mut body,
                        &RequestHealthConfig {
                            optimization_mode: mode,
                            ..enabled_config()
                        },
                        context(),
                    )
                    .unwrap();
                    let diagnostic = diagnostic.unwrap();
                    assert_eq!(bytes, serde_json::to_vec(&body).unwrap());
                    assert_eq!(diagnostic.original_bytes, original_bytes);
                    assert_eq!(diagnostic.optimized_bytes, bytes.len());
                    assert_eq!(diagnostic.item_count, expected_sizes.len());
                    assert_eq!(
                        diagnostic.largest_item_bytes,
                        *expected_sizes.iter().max().unwrap()
                    );
                    assert_eq!(diagnostic.media_bytes, expected_media.iter().sum::<usize>());
                    assert_eq!(
                        diagnostic.media_items,
                        expected_media.iter().filter(|bytes| **bytes > 0).count()
                    );
                    let actual_breakdown = diagnostic
                        .breakdown
                        .into_iter()
                        .map(|row| (row.category, (row.item_count, row.bytes)))
                        .collect::<HashMap<_, _>>();
                    assert_eq!(actual_breakdown, expected_breakdown);
                    REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 1));
                    REQUEST_JSON_BYTES.with(|count| assert_eq!(count.get(), bytes.len()));
                    DIAGNOSTIC_MEASUREMENT_BYTES
                        .with(|count| assert_eq!(count.get(), expected_metadata_bytes));
                }
            }
        }
    }

    #[test]
    fn diagnostics_measure_the_exact_forwarded_json() {
        let original = json!({
            "input": [{
                "type": "message",
                "content": "x".repeat(128 * 1024),
                "internal_chat_message_metadata_passthrough": {
                    "fixture": ["\n\"\u{e9}", null, true, 1.25]
                }
            }]
        });
        let original_bytes = serde_json::to_vec(&original).unwrap().len();
        let item_bytes = serde_json::to_vec(&original["input"][0]).unwrap().len();
        let mut optimized = original.clone();
        optimized["input"][0]
            .as_object_mut()
            .unwrap()
            .remove("internal_chat_message_metadata_passthrough");

        for (mode, expected) in [
            (RequestOptimizationMode::Safe, &optimized),
            (RequestOptimizationMode::Diagnose, &original),
        ] {
            let mut body = original.clone();
            let config = RequestHealthConfig {
                optimization_mode: mode,
                ..enabled_config()
            };
            let (diagnostic, serialized) = inspect_and_serialize(
                &mut body,
                &config,
                RequestHealthContext {
                    trace_id: Some("exact-request-size"),
                    session_id: "exact-request-size",
                    ..context()
                },
            )
            .unwrap()
            .expect("request diagnostics");
            assert_eq!(&body, expected);
            assert_eq!(serialized, serde_json::to_vec(expected).unwrap());
            assert_eq!(diagnostic.original_bytes, original_bytes);
            assert_eq!(diagnostic.optimized_bytes, serialized.len());
            assert_eq!(diagnostic.bytes_removed, original_bytes - serialized.len());
            assert_eq!(diagnostic.largest_item_bytes, item_bytes);
        }
    }

    #[test]
    fn diagnostic_categories_and_endpoints_do_not_retain_untrusted_values() {
        let mut body = json!({"input":[
            {"type":"synthetic-type-secret", "content":"x".repeat(LARGE_ITEM_BYTES)},
            {"role":"synthetic-role-secret", "content":"redacted fixture"},
            {"type":"function_call", "name":"fixture", "call_id":"fixture", "arguments":"{}"}
        ]});
        let before = body.clone();
        let diagnostic = inspect_and_optimize(
            &mut body,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("category-redaction"),
                session_id: "category-redaction-session",
                endpoint: "/v1/responses?api_key=synthetic-query-secret#synthetic-fragment-secret",
                ..context()
            },
        )
        .expect("diagnostic");
        let serialized = serde_json::to_string(&diagnostic).unwrap();
        for secret in [
            "synthetic-type-secret",
            "synthetic-role-secret",
            "synthetic-query-secret",
            "synthetic-fragment-secret",
        ] {
            assert!(
                !serialized.contains(secret),
                "diagnostics must not retain untrusted type, role, or query values"
            );
        }
        assert_eq!(diagnostic.endpoint, "/v1/responses");
        assert!(diagnostic
            .breakdown
            .iter()
            .any(|row| row.category == "function_call"));
        assert_eq!(
            body, before,
            "redaction must never alter the forwarded request"
        );
    }

    #[test]
    fn reports_orphaned_tool_outputs_without_storing_content() {
        let mut body = json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "missing-call",
                "output": "secret tool output"
            }]
        });
        let diagnostic =
            inspect_and_optimize(&mut body, &enabled_config(), context()).expect("diagnostic");

        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
        let serialized = serde_json::to_string(&diagnostic).expect("serialize diagnostic");
        assert!(!serialized.contains("secret tool output"));
    }

    #[test]
    fn correlation_ids_match_outputs_and_detect_duplicate_calls() {
        let mut matched = json!({
            "input": [{
                "type": "function_call",
                "id": "first-call-item",
                "call_id": "shared-call",
                "name": "fixture",
                "arguments": "{}"
            }, {
                "type": "function_call",
                "id": "second-call-item",
                "call_id": "shared-call",
                "name": "fixture",
                "arguments": "{}"
            }, {
                "type": "function_call_output",
                "id": "separate-output-item",
                "call_id": "shared-call",
                "output": "redacted fixture"
            }]
        });
        let diagnostic = inspect_and_optimize(
            &mut matched,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("item-id-matched-output"),
                session_id: "item-id-matched-session",
                ..context()
            },
        )
        .expect("diagnostic");
        assert!(!diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "duplicate_tool_call_id" && finding.count == 1));
    }

    #[test]
    fn official_responses_client_actions_are_correlated() {
        let mut body = json!({
            "input": [
                {"type": "apply_patch_call", "call_id": "patch-call"},
                {"type": "apply_patch_call_output", "call_id": "patch-call", "output": "ok"},
                {"type": "shell_call", "call_id": "shell-call"},
                {"type": "shell_call_output", "call_id": "shell-call", "output": []},
                {"type": "program", "call_id": "program-call"},
                {"type": "program_output", "call_id": "program-call", "result": "ok"},
                {"type": "computer_call", "call_id": "computer-call"},
                {"type": "computer_call_output", "call_id": "computer-call", "output": []},
                {"type": "mcp_call", "id": "mcp-call", "output": "ok"},
                {"type": "mcp_call", "id": "mcp-call", "output": "ok"},
                {"type": "clock_call", "call_id": "clock-call"},
                {"type": "clock_call_output", "call_id": "clock-call", "output": "ok"},
                {"type": "video_metadata_call", "call_id": "metadata-call"},
                {"type": "video_metadata_call_output", "call_id": "metadata-call", "output": "ok"},
                {"type": "video_read_call", "call_id": "video-call"},
                {"type": "video_read_call_output", "call_id": "video-call", "output": "ok"},
                {"type": "local_shell_call", "call_id": "legacy-shell-call"},
                {"type": "local_shell_call_output", "call_id": "legacy-shell-call", "output": "ok"}
            ]
        });
        let diagnostic = inspect_and_optimize(
            &mut body,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("official-client-actions"),
                session_id: "official-client-actions-session",
                ..context()
            },
        )
        .expect("diagnostic");

        assert!(!diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "duplicate_tool_call_id" && finding.count == 1));
        for category in [
            "apply_patch_call",
            "apply_patch_call_output",
            "shell_call",
            "shell_call_output",
            "program",
            "program_output",
            "computer_call",
            "computer_call_output",
            "mcp_call",
            "clock_call",
            "clock_call_output",
            "video_metadata_call",
            "video_metadata_call_output",
            "video_read_call",
            "video_read_call_output",
        ] {
            assert!(
                diagnostic
                    .breakdown
                    .iter()
                    .any(|row| row.category == category),
                "missing category {category}"
            );
        }

        let mut orphaned = json!({
            "input": [{
                "type": "shell_call_output",
                "call_id": "missing-shell-call",
                "output": []
            }]
        });
        let diagnostic = inspect_and_optimize(
            &mut orphaned,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("official-client-action-orphan"),
                session_id: "official-client-action-orphan-session",
                ..context()
            },
        )
        .expect("orphan diagnostic");
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
    }

    #[test]
    fn regression_item_ids_are_not_tool_call_correlation_ids() {
        let mut output_only = json!({
            "input": [{
                "type": "function_call_output",
                "id": "output-item",
                "output": "redacted fixture"
            }, {
                "type": "tool_search_output",
                "id": "search-output-item",
                "tools": []
            }]
        });
        let diagnostic = inspect_and_optimize(
            &mut output_only,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("item-id-only-output"),
                session_id: "item-id-only-session",
                ..context()
            },
        )
        .expect("diagnostic");
        assert!(!diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));

        let mut mismatched = json!({
            "input": [{
                "type": "function_call",
                "id": "call-item",
                "call_id": "actual-call",
                "name": "fixture",
                "arguments": "{}"
            }, {
                "type": "function_call_output",
                "call_id": "call-item",
                "output": "redacted fixture"
            }]
        });
        let diagnostic = inspect_and_optimize(
            &mut mismatched,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("item-id-mismatched-output"),
                session_id: "item-id-mismatched-session",
                ..context()
            },
        )
        .expect("diagnostic");
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
    }

    #[test]
    fn snapshot_hides_historical_diagnostics_when_advisories_are_disabled() {
        let mut body = json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "missing-call",
                "output": "secret tool output"
            }]
        });
        inspect_and_optimize(&mut body, &enabled_config(), context()).expect("diagnostic");

        let mut disabled = enabled_config();
        disabled.enabled = false;
        assert!(snapshot(disabled).diagnostics.is_empty());
    }

    #[test]
    fn snapshot_keeps_diagnostics_when_only_windows_notifications_are_disabled() {
        let mut body = json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "missing-call",
                "output": "secret tool output"
            }]
        });
        inspect_and_optimize(&mut body, &enabled_config(), context()).expect("diagnostic");

        let disabled_notifications = RequestHealthConfig {
            windows_notifications_enabled: false,
            ..enabled_config()
        };
        assert!(!snapshot(disabled_notifications).diagnostics.is_empty());
    }

    #[test]
    fn review_mode_off_keeps_diagnostics_without_requiring_approval() {
        let mut body = json!({
            "input": [{
                "type": "function_call_output",
                "call_id": "missing-call",
                "output": "secret tool output"
            }]
        });
        let config = RequestHealthConfig {
            review_mode: RequestHealthReviewMode::Off,
            ..enabled_config()
        };

        let request_context = RequestHealthContext {
            trace_id: Some("review-off-diagnostic"),
            session_id: "review-off-session",
            ..context()
        };
        let diagnostic = inspect_and_optimize(&mut body, &config, request_context)
            .expect("diagnostics remain enabled");
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "orphaned_tool_output"));
        assert!(review_finding(&config, "review-off-diagnostic", "review-off-session").is_none());
        assert!(snapshot(config)
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.trace_id.as_deref() == Some("review-off-diagnostic")));
    }

    #[test]
    fn reports_search_history_mismatch_and_clears_after_standard_or_lite_repair() {
        for lite in [false, true] {
            let mut body = json!({
                "model":"gpt-6.1-sol", "tools":[],
                "input":[{"type":"web_search_call","id":"ws_1","action":{"query":"private query"}}]
            });
            let mut request_context = context();
            request_context.model = "gpt-6.1-sol";
            let diagnostic =
                inspect_and_optimize(&mut body, &enabled_config(), request_context.clone())
                    .unwrap();
            assert!(diagnostic.findings.iter().any(|finding| {
                finding.code == "undeclared_web_search_history" && finding.count == 1
            }));
            assert!(!serde_json::to_string(&diagnostic)
                .unwrap()
                .contains("private query"));
            assert!(super::super::providers::codex_web_search_history::ensure_web_search_declared_for_history(
                &mut body, lite
            ));
            let diagnostic =
                inspect_and_optimize(&mut body, &enabled_config(), request_context).unwrap();
            assert!(!diagnostic
                .findings
                .iter()
                .any(|finding| finding.code == "undeclared_web_search_history"));
            assert_eq!(body["tool_choice"], "none");
        }
    }

    #[test]
    fn search_history_mismatch_check_excludes_other_transports_and_models() {
        for (app, endpoint, model) in [
            ("claude", "/v1/responses", "gpt-6.1-sol"),
            ("codex", "/v1/chat/completions", "gpt-6.1-sol"),
            ("codex", "/v1/responses/compact", "gpt-6.1-sol"),
            ("codex", "/v1/responses", "qwen3"),
        ] {
            let mut request_context = context();
            request_context.app_type = app;
            request_context.endpoint = endpoint;
            request_context.wire_responses = matches!(endpoint, "/responses" | "/v1/responses");
            request_context.model = model;
            let mut body = json!({"input":[{"type":"web_search_call"}]});
            let diagnostic =
                inspect_and_optimize(&mut body, &enabled_config(), request_context).unwrap();
            assert!(!diagnostic
                .findings
                .iter()
                .any(|finding| finding.code == "undeclared_web_search_history"));
        }
    }

    #[test]
    fn contract_checks_use_final_wire_transport_and_accept_server_held_calls() {
        for server_context in [
            json!({"previous_response_id":"private"}),
            json!({"conversation":{"id":"private"}}),
        ] {
            let mut body = json!({"input":[{"type":"function_call_output","call_id":"server-call","output":"private"}]});
            body.as_object_mut()
                .unwrap()
                .extend(server_context.as_object().unwrap().clone());
            let diagnostic = inspect_and_optimize(&mut body, &enabled_config(), context()).unwrap();
            assert!(!diagnostic
                .findings
                .iter()
                .any(|finding| finding.code == "orphaned_tool_output"));
        }
        let mut body = json!({"model":false,"stream":"private"});
        let mut converted = context();
        converted.wire_responses = false;
        let diagnostic = inspect_and_optimize(&mut body, &enabled_config(), converted).unwrap();
        assert!(!diagnostic
            .findings
            .iter()
            .any(|finding| finding.code.starts_with("responses_")));
        let diagnostic = inspect_and_optimize(&mut body, &enabled_config(), context()).unwrap();
        assert!(diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "responses_field_type"));
        assert!(!diagnostic.blocked);
    }

    #[test]
    fn image_bytes_are_counted_from_nested_payload_and_bypass_preflight_risk() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let mut body = json!({
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": {
                        "url": format!("data:image/png;base64,{}", "a".repeat(120_000))
                    }
                }]
            }]
        });
        let diagnostic = inspect_and_optimize(&mut body, &config, context()).expect("diagnostic");

        assert!(diagnostic.threshold_exceeded);
        assert!(diagnostic.media_dominated);
        assert_eq!(diagnostic.media_items, 1);
        assert!(diagnostic.media_bytes >= 120_000);
        assert_eq!(diagnostic.recommended_action, "continue_once");
        assert!(review_finding(&config, "trace-1", "session-1").is_none());
    }

    #[test]
    fn safe_mode_removes_only_known_transport_metadata() {
        let mut body = json!({
            "input": [{
                "type": "message",
                "role": "user",
                "content": "keep",
                "internal_chat_message_metadata_passthrough": {"secret": true}
            }]
        });
        let diagnostic =
            inspect_and_optimize(&mut body, &enabled_config(), context()).expect("diagnostic");

        assert_eq!(body["input"][0]["content"], "keep");
        assert!(body["input"][0]
            .get("internal_chat_message_metadata_passthrough")
            .is_none());
        assert!(diagnostic.bytes_removed > 0);
    }

    #[test]
    fn regression_safe_cleanup_preserves_tool_schemas_and_structured_payloads() {
        let mut body = json!({
            "metadata": {"internal_chat_message_metadata_passthrough": "application value"},
            "tools": [{
                "type": "function",
                "name": "inspect_metadata",
                "strict": true,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "internal_chat_message_metadata_passthrough": {"type": "string"}
                    },
                    "required": ["internal_chat_message_metadata_passthrough"],
                    "additionalProperties": false
                }
            }],
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "redacted fixture",
                    "internal_chat_message_metadata_passthrough": {"application": true}
                }],
                "internal_chat_message_metadata_passthrough": {"transport": true}
            }, {
                "type": "function_call_output",
                "output": [{
                    "type": "input_text",
                    "text": "redacted fixture",
                    "internal_chat_message_metadata_passthrough": {"application": true}
                }]
            }, {
                "type": "future_item",
                "internal_chat_message_metadata_passthrough": {"application": true}
            }]
        });
        let mut expected = body.clone();
        expected["input"][0]
            .as_object_mut()
            .expect("message")
            .remove("internal_chat_message_metadata_passthrough");

        let diagnostic = inspect_and_optimize(
            &mut body,
            &enabled_config(),
            RequestHealthContext {
                trace_id: Some("safe-schema-preservation"),
                session_id: "safe-schema-session",
                ..context()
            },
        )
        .expect("diagnostic");

        assert_eq!(body, expected);
        assert!(diagnostic.bytes_removed > 0);
    }

    #[test]
    fn safe_cleanup_recognizes_message_and_reasoning_envelopes() {
        for (key, item) in [
            ("messages", json!({"role":"assistant","content":"fixture"})),
            (
                "contents",
                json!({"role":"model","parts":[{"text":"fixture"}]}),
            ),
            (
                "input",
                json!({
                    "type":"reasoning",
                    "summary":[{
                        "type":"summary_text",
                        "text":"fixture",
                        "internal_chat_message_metadata_passthrough":{"application":true}
                    }],
                    "encrypted_content":"redacted opaque fixture"
                }),
            ),
        ] {
            let mut body = json!({key:[item]});
            let expected = body.clone();
            body[key][0].as_object_mut().expect("message").insert(
                "internal_chat_message_metadata_passthrough".to_string(),
                json!({"transport":true}),
            );
            remove_safe_transport_metadata(&mut body).unwrap();
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn diagnose_mode_does_not_mutate_request() {
        let mut body = json!({
            "input": [{
                "type": "message",
                "internal_chat_message_metadata_passthrough": {"value": 1}
            }]
        });
        let original = body.clone();
        let config = RequestHealthConfig {
            optimization_mode: RequestOptimizationMode::Diagnose,
            ..enabled_config()
        };

        inspect_and_optimize(&mut body, &config, context()).expect("diagnostic");
        assert_eq!(body, original);
    }

    #[test]
    fn first_oversized_codex_turn_arms_pre_dispatch_review() {
        let config = enabled_config();
        let mut oversized_context = context();
        oversized_context.session_id = "session-oversized-diagnostic-only";
        oversized_context.trace_id = Some("trace-oversized-first");
        let mut body = json!({
            "input": [{"type": "message", "content": "x".repeat(1_200_000)}]
        });
        let first = inspect_and_optimize(&mut body, &config, oversized_context.clone())
            .expect("diagnostic");
        assert!(first.token_limit_exceeded);
        assert!(!first.blocked);
        assert!(first.compaction_recommended);
        let finding = review_finding(
            &config,
            "trace-oversized-first",
            "session-oversized-diagnostic-only",
        )
        .expect("first oversized request should require review");
        assert_eq!(finding.code, "oversized_request_preflight");

        oversized_context.trace_id = Some("trace-oversized-second");
        let second = inspect_and_optimize(&mut body, &config, oversized_context.clone())
            .expect("diagnostic");
        assert!(second.token_limit_exceeded);
        assert!(!second.blocked);

        let mut smaller = json!({
            "input": [{"type": "message", "content": "x".repeat(80_000)}]
        });
        oversized_context.trace_id = Some("trace-oversized-reduced");
        let reduced = inspect_and_optimize(&mut smaller, &config, oversized_context.clone())
            .expect("diagnostic");
        assert!(!reduced.token_limit_exceeded);
        assert!(!reduced.compaction_recommended);
        assert!(!reduced.blocked);

        let mut compaction_context = oversized_context;
        compaction_context.trace_id = Some("trace-compaction");
        compaction_context.compaction_request = true;
        let compaction = inspect_and_optimize(&mut body, &config, compaction_context)
            .expect("compaction diagnostic");
        assert!(compaction.token_limit_exceeded);
        assert!(!compaction.compaction_recommended);
        assert!(!compaction.blocked);
        assert!(
            review_finding(&config, "trace-compaction", compaction.session_id.as_str()).is_none()
        );
    }

    #[test]
    fn review_mode_can_delay_or_disable_first_request_prompt() {
        let session_id = "review-mode-session";
        let trace_id = "review-mode-trace";
        let mut body = json!({
            "input": [{"type": "message", "content": "x".repeat(1_200_000)}]
        });
        let mut request_context = context();
        request_context.session_id = session_id;
        request_context.trace_id = Some(trace_id);
        inspect_and_optimize(&mut body, &enabled_config(), request_context).expect("diagnostic");

        let delayed = RequestHealthConfig {
            review_mode: RequestHealthReviewMode::SustainedGrowth,
            ..enabled_config()
        };
        assert!(review_finding(&delayed, trace_id, session_id).is_none());

        let disabled = RequestHealthConfig {
            review_mode: RequestHealthReviewMode::Off,
            ..enabled_config()
        };
        assert!(review_finding(&disabled, trace_id, session_id).is_none());
    }

    #[test]
    fn recommends_native_compaction_only_for_real_codex_thread_ids() {
        let mut body = json!({"input": [{"type": "message", "content": "x".repeat(1_200_000)}]});
        let mut missing_thread = context();
        missing_thread.session_client_provided = false;
        let without_thread =
            inspect_and_optimize(&mut body, &enabled_config(), missing_thread).expect("diagnostic");
        assert!(!without_thread.compaction_recommended);

        let mut non_codex = context();
        non_codex.app_type = "claude";
        let for_other_app =
            inspect_and_optimize(&mut body, &enabled_config(), non_codex).expect("diagnostic");
        assert!(!for_other_app.compaction_recommended);
    }

    #[test]
    fn flags_sustained_uncached_growth_only_after_warmup() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        for (trace, input_tokens, expected_alert) in [
            ("health-growth-1", 100_000, false),
            ("health-growth-2", 106_000, false),
            ("health-growth-3", 113_000, true),
        ] {
            let mut body = json!({
                "input": [{"type": "message", "content": "x".repeat(70_000)}]
            });
            let context = RequestHealthContext {
                trace_id: Some(trace),
                session_id: "health-growth-session",
                app_type: "codex",
                provider_id: "provider-1",
                provider_name: "Provider One",
                model: "model-1",
                endpoint: "/responses",
                wire_responses: true,
                client_request_bytes: 70_000,
                compaction_request: false,
                session_client_provided: true,
            };
            inspect_and_optimize(&mut body, &config, context).expect("diagnostic");
            let alert = record_usage_for_config(&config, trace, input_tokens, 0);
            assert_eq!(alert.is_some(), expected_alert);
        }
    }

    #[test]
    fn arms_preflight_from_sustained_finalized_body_growth_without_usage() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let session_id = "body-growth-session";
        for (trace, payload_bytes) in [
            ("body-growth-1", 70_000),
            ("body-growth-2", 75_000),
            ("body-growth-3", 80_000),
        ] {
            let mut body = json!({
                "input": [{"type": "message", "content": "x".repeat(payload_bytes)}]
            });
            let mut request_context = context();
            request_context.trace_id = Some(trace);
            request_context.session_id = session_id;
            inspect_and_optimize(&mut body, &config, request_context).expect("diagnostic");
        }

        let finding = session_review_risks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .expect("preflight risk");
        assert_eq!(finding.code, "sustained_request_growth");
    }

    #[test]
    fn regression_growth_risk_resets_after_small_media_or_compaction_turns() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            review_mode: RequestHealthReviewMode::SustainedGrowth,
            ..enabled_config()
        };
        for (kind, session_id) in [
            ("small", "growth-reset-small-session"),
            ("media", "growth-reset-media-session"),
            ("compaction", "growth-reset-compaction-session"),
        ] {
            for (index, payload_bytes) in [70_000, 75_000, 80_000].into_iter().enumerate() {
                let trace_id = format!("growth-reset-{kind}-{index}");
                let mut body = json!({"input":"x".repeat(payload_bytes)});
                inspect_and_optimize(
                    &mut body,
                    &config,
                    RequestHealthContext {
                        trace_id: Some(&trace_id),
                        session_id,
                        ..context()
                    },
                )
                .expect("diagnostic");
            }
            assert!(review_finding(&config, "unused", session_id).is_some());

            let mut body = match kind {
                "media" => json!({"input":[{
                    "type":"message",
                    "role":"user",
                    "content":[{
                        "type":"input_image",
                        "image_url":format!("data:image/png;base64,{}", "a".repeat(120_000))
                    }]
                }]}),
                "compaction" => json!({"input":"x".repeat(90_000)}),
                _ => json!({"input":"recovered"}),
            };
            let reset_trace = format!("growth-reset-{kind}-boundary");
            inspect_and_optimize(
                &mut body,
                &config,
                RequestHealthContext {
                    trace_id: Some(&reset_trace),
                    session_id,
                    compaction_request: kind == "compaction",
                    ..context()
                },
            )
            .expect("diagnostic");
            assert!(
                review_finding(&config, &reset_trace, session_id).is_none(),
                "{kind} should reset sustained growth"
            );

            let mut next_body = json!({"input":"still recovered"});
            let next_trace = format!("growth-reset-{kind}-next");
            inspect_and_optimize(
                &mut next_body,
                &config,
                RequestHealthContext {
                    trace_id: Some(&next_trace),
                    session_id,
                    ..context()
                },
            )
            .expect("diagnostic");
            assert!(review_finding(&config, &next_trace, session_id).is_none());
        }
    }

    #[test]
    fn regression_preflight_risk_uses_current_threshold() {
        let inspected_config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let session_id = "current-review-threshold-session";
        for (index, payload_bytes) in [70_000, 75_000, 80_000].into_iter().enumerate() {
            let trace_id = format!("current-review-threshold-{index}");
            let mut body = json!({"input":"x".repeat(payload_bytes)});
            inspect_and_optimize(
                &mut body,
                &inspected_config,
                RequestHealthContext {
                    trace_id: Some(&trace_id),
                    session_id,
                    ..context()
                },
            )
            .expect("diagnostic");
        }
        assert!(
            review_finding(&inspected_config, "current-review-threshold-2", session_id).is_some()
        );

        let mut current_config = inspected_config;
        current_config.large_request_threshold_bytes = 128 * 1024;
        for mode in [
            RequestHealthReviewMode::FirstLargeRequest,
            RequestHealthReviewMode::SustainedGrowth,
        ] {
            current_config.review_mode = mode;
            assert!(
                review_finding(&current_config, "current-review-threshold-2", session_id).is_none()
            );
        }
    }

    #[test]
    fn delayed_usage_for_an_old_small_turn_does_not_clear_current_growth() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            review_mode: RequestHealthReviewMode::SustainedGrowth,
            ..enabled_config()
        };
        let session_id = "delayed-usage-current-growth-session";
        let mut small = json!({"input":"small fixture"});
        inspect_and_optimize(
            &mut small,
            &config,
            RequestHealthContext {
                trace_id: Some("delayed-usage-old-small"),
                session_id,
                ..context()
            },
        )
        .expect("diagnostic");
        for (index, payload_bytes) in [70_000, 75_000, 80_000].into_iter().enumerate() {
            let trace_id = format!("delayed-usage-large-{index}");
            let mut body = json!({"input":"x".repeat(payload_bytes)});
            inspect_and_optimize(
                &mut body,
                &config,
                RequestHealthContext {
                    trace_id: Some(&trace_id),
                    session_id,
                    ..context()
                },
            )
            .expect("diagnostic");
        }

        assert!(record_usage_for_config(&config, "delayed-usage-old-small", 100, 0).is_some());
        assert!(review_finding(&config, "delayed-usage-large-2", session_id).is_some());
        assert!(session_review_risks()
            .lock()
            .expect("risks")
            .contains_key(session_id));
    }

    #[test]
    fn fallback_replaces_the_same_trace_without_counting_as_another_turn() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let session_id = "fallback-contract-session";
        for (trace, payload_bytes, provider, expected_count) in [
            ("fallback-contract-1", 70_000, "provider-1", 1),
            ("fallback-contract-2", 75_000, "provider-1", 2),
            ("fallback-contract-2", 80_000, "provider-2", 2),
        ] {
            let mut body = json!({"input":"x".repeat(payload_bytes)});
            let mut request_context = context();
            request_context.session_id = session_id;
            request_context.trace_id = Some(trace);
            request_context.provider_id = provider;
            inspect_and_optimize(&mut body, &config, request_context).unwrap();
            let diagnostics = snapshot(config.clone()).diagnostics;
            let turns = diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.session_id == session_id)
                .collect::<Vec<_>>();
            assert_eq!(turns.len(), expected_count);
            assert_eq!(turns[0].provider_id, provider);
            assert!(turns[0].anomaly.is_none());
        }
        assert!(record_usage_for_config(&config, "fallback-contract-2", 100_000, 0).is_none());
        let mut third = json!({"input":"x".repeat(90_000)});
        let mut request_context = context();
        request_context.session_id = session_id;
        request_context.trace_id = Some("fallback-contract-3");
        inspect_and_optimize(&mut third, &config, request_context).unwrap();
        let store = diagnostics_store().lock().unwrap();
        let latest = store.iter().rfind(|d| d.session_id == session_id).unwrap();
        assert_eq!(
            latest.anomaly.as_ref().unwrap().code,
            "sustained_request_growth"
        );
    }

    #[test]
    fn native_review_resolution_is_single_use_and_body_hash_bound() {
        let token = "single-use-review-token";
        let trace_id = "single-use-review-trace";
        let session_id = "single-use-review-session";
        let body_hash = wire_body_hash(br#"{"input":"frozen"}"#);
        let dispatch_hash = wire_body_hash(b"provider-1|POST|https://example.test/responses");
        let (sender, receiver) = oneshot::channel();
        pending_reviews()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                token.to_string(),
                PendingReview {
                    trace_id: trace_id.to_string(),
                    session_id: session_id.to_string(),
                    body_hash: body_hash.clone(),
                    dispatch_hash: dispatch_hash.clone(),
                    sender,
                },
            );

        assert!(!resolve_pending_review(
            token,
            &wire_body_hash(br#"{"input":"different"}"#),
            ReviewDecision::ContinueOnce,
        ));
        assert!(resolve_pending_review(
            token,
            &body_hash,
            ReviewDecision::ContinueOnce,
        ));
        assert_eq!(
            receiver.blocking_recv().expect("review decision"),
            ReviewDecision::ContinueOnce
        );
        assert!(payload_was_approved(
            trace_id,
            session_id,
            &body_hash,
            &dispatch_hash
        ));
        assert!(!payload_was_approved(
            trace_id,
            "another-session",
            &body_hash,
            &dispatch_hash
        ));
        assert!(!payload_was_approved(
            trace_id,
            session_id,
            &body_hash,
            &wire_body_hash(b"provider-2|POST|https://example.test/responses")
        ));
        assert!(!resolve_pending_review(
            token,
            &body_hash,
            ReviewDecision::ContinueOnce,
        ));
    }

    #[test]
    fn summarize_restart_decision_does_not_approve_the_blocked_payload() {
        let token = "compact-restart-review-token";
        let trace_id = "compact-restart-review-trace";
        let session_id = "compact-restart-review-session";
        let body_hash = wire_body_hash(br#"{"input":"oversized"}"#);
        let dispatch_hash = wire_body_hash(b"provider-1|POST|https://example.test/responses");
        let (sender, receiver) = oneshot::channel();
        pending_reviews()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                token.to_string(),
                PendingReview {
                    trace_id: trace_id.to_string(),
                    session_id: session_id.to_string(),
                    body_hash: body_hash.clone(),
                    dispatch_hash: dispatch_hash.clone(),
                    sender,
                },
            );

        assert!(resolve_pending_review(
            token,
            &body_hash,
            ReviewDecision::SummarizeAndRestart,
        ));
        assert_eq!(
            receiver.blocking_recv().expect("review decision"),
            ReviewDecision::SummarizeAndRestart
        );
        assert!(!payload_was_approved(
            trace_id,
            session_id,
            &body_hash,
            &dispatch_hash
        ));
    }

    fn pending_review_fixture(sender: oneshot::Sender<ReviewDecision>) -> PendingReview {
        PendingReview {
            trace_id: "registration-fixture-trace".to_string(),
            session_id: "registration-fixture-session".to_string(),
            body_hash: wire_body_hash(b"redacted fixture"),
            dispatch_hash: wire_body_hash(b"provider|POST|https://example.test/responses"),
            sender,
        }
    }

    #[test]
    fn regression_registration_rechecks_canonical_notification_state() {
        for config in [
            RequestHealthConfig {
                enabled: false,
                ..RequestHealthConfig::default()
            },
            RequestHealthConfig {
                review_mode: RequestHealthReviewMode::Off,
                ..enabled_config()
            },
            RequestHealthConfig {
                windows_notifications_enabled: false,
                ..enabled_config()
            },
            RequestHealthConfig {
                windows_notifications_snoozed_until_ms: Some(i64::MAX),
                ..enabled_config()
            },
        ] {
            let reviews = Mutex::new(HashMap::new());
            assert_eq!(cancel_reviews_in(&reviews), 0);
            let (sender, _receiver) = oneshot::channel();
            let result = register_pending_review(
                &reviews,
                "canonical-disabled-token",
                pending_review_fixture(sender),
                || config,
                |_| panic!("disabled canonical settings must not display a review"),
                || panic!("skipped review needs no failure cleanup"),
            )
            .expect("registration");

            assert!(matches!(
                result,
                ReviewRegistration::Skipped(PreflightReviewOutcome::ContinueOnce)
            ));
            assert!(reviews.lock().expect("reviews").is_empty());
        }
    }

    #[test]
    fn regression_disable_cancellation_cannot_miss_review_during_display() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier, TryLockError};

        let reviews = Arc::new(Mutex::new(HashMap::new()));
        let enabled = Arc::new(AtomicBool::new(true));
        let showing = Arc::new(Barrier::new(2));
        let release_display = Arc::new(Barrier::new(2));
        let (sender, receiver) = oneshot::channel();

        let registration = {
            let reviews = Arc::clone(&reviews);
            let enabled = Arc::clone(&enabled);
            let showing = Arc::clone(&showing);
            let release_display = Arc::clone(&release_display);
            std::thread::spawn(move || {
                register_pending_review(
                    &reviews,
                    "disable-during-display-token",
                    pending_review_fixture(sender),
                    || RequestHealthConfig {
                        enabled: enabled.load(Ordering::SeqCst),
                        ..RequestHealthConfig::default()
                    },
                    |_| {
                        showing.wait();
                        release_display.wait();
                        Ok(None)
                    },
                    || panic!("successful display needs no failure cleanup"),
                )
            })
        };
        showing.wait();
        let registration_holds_lock = matches!(reviews.try_lock(), Err(TryLockError::WouldBlock));
        enabled.store(false, Ordering::SeqCst);
        let cancellation = {
            let reviews = Arc::clone(&reviews);
            std::thread::spawn(move || cancel_reviews_in(&reviews))
        };
        release_display.wait();

        assert!(matches!(
            registration.join().expect("registration thread"),
            Ok(ReviewRegistration::Waiting(config)) if config.enabled
        ));
        assert_eq!(cancellation.join().expect("cancellation thread"), 1);
        assert_eq!(
            receiver.blocking_recv().expect("cancelled review"),
            ReviewDecision::ContinueOnce
        );
        assert!(registration_holds_lock);
        assert!(reviews.lock().expect("reviews").is_empty());
    }

    #[test]
    fn regression_notification_display_failure_removes_pending_review() {
        let overlay_visible = std::cell::Cell::new(false);
        let reviews = Mutex::new(HashMap::new());
        let (sender, _receiver) = oneshot::channel();
        let result = register_pending_review(
            &reviews,
            "failed-display-token",
            pending_review_fixture(sender),
            enabled_config,
            |_| {
                overlay_visible.set(true);
                Err("fixture display failure".to_string())
            },
            || overlay_visible.set(false),
        );

        assert!(matches!(result, Err(error) if error == "fixture display failure"));
        assert!(reviews.lock().expect("reviews").is_empty());
        assert!(!overlay_visible.get());
    }

    #[test]
    fn summary_handoff_guard_blocks_retries_until_released() {
        let session_id = "summary-handoff-retry-session";
        let guard = begin_summary_handoff(session_id).expect("acquire handoff guard");
        assert!(summary_handoff_active(session_id));
        assert!(begin_summary_handoff(session_id).is_none());

        drop(guard);

        assert!(!summary_handoff_active(session_id));
        assert!(begin_summary_handoff(session_id).is_some());
    }

    fn review_payload(json: &[u8], compress: bool) -> FinalizedRequestPayload {
        FinalizedRequestPayload::from_transformed_json(
            json.len(),
            json.to_vec(),
            &mut http::HeaderMap::new(),
            compress,
        )
        .expect("finalize review payload")
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn oversized_request_is_diagnosed_without_native_review_on_other_platforms() {
        let session_id = "portable-request-review-session";
        let trace_id = "portable-request-review-trace";
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let mut body = json!({"input": "x".repeat(70_000)});
        let mut request_context = context();
        request_context.session_id = session_id;
        request_context.trace_id = Some(trace_id);
        inspect_and_optimize(&mut body, &config, request_context).expect("request diagnostic");
        assert!(review_finding(&config, trace_id, session_id).is_some());
        let body = serde_json::to_vec(&body).expect("request JSON");

        let result = review_before_upstream_with_config(
            || config.clone(),
            trace_id,
            session_id,
            true,
            "gpt-test",
            &review_payload(&body, false),
            "provider|POST|https://example.test/responses",
            false,
        )
        .await;

        assert_eq!(result, Ok(PreflightReviewOutcome::NotRequired));
    }

    #[tokio::test]
    async fn active_summary_handoff_rejects_a_codex_retry_before_risk_recalculation() {
        let session_id = "summary-handoff-preflight-session";
        let _guard = begin_summary_handoff(session_id).expect("acquire handoff guard");
        let result = review_before_upstream_with_config(
            enabled_config,
            "retry-trace",
            session_id,
            true,
            "gpt-test",
            &review_payload(br#"{"input":"same oversized payload"}"#, false),
            "provider|POST|https://example.test/responses",
            false,
        )
        .await;

        assert_eq!(
            result,
            Err("Request blocked while the session summary handoff is in progress".to_string())
        );
    }

    #[tokio::test]
    async fn manual_summary_turn_bypasses_active_handoff_guard() {
        let session_id = "summary-handoff-summary-turn";
        let _guard = begin_summary_handoff(session_id).expect("acquire handoff guard");
        let body = serde_json::to_vec(&json!({
            "input":[{
                "type":"message",
                "role":"user",
                "content":crate::codex_desktop::manual_summary_request_prompt()
            }]
        }))
        .expect("summary body");

        let result = review_before_upstream_with_config(
            enabled_config,
            "summary-trace",
            session_id,
            true,
            "gpt-test",
            &review_payload(&body, true),
            "provider|POST|https://example.test/responses",
            false,
        )
        .await;

        assert_eq!(result, Ok(PreflightReviewOutcome::NotRequired));
    }

    #[test]
    fn forged_manual_summary_marker_is_not_internal_without_active_handoff() {
        let session_id = "forged-summary-marker";
        let body = serde_json::to_vec(&json!({
            "input":[{
                "type":"message",
                "role":"user",
                "content":crate::codex_desktop::manual_summary_request_prompt()
            }]
        }))
        .expect("summary body");

        assert!(is_manual_summary_request(&body));
        assert!(!is_active_manual_summary_request(session_id, &body));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn disabled_windows_notifications_continue_without_creating_a_review() {
        let config = RequestHealthConfig {
            windows_notifications_enabled: false,
            ..enabled_config()
        };
        let result = review_before_upstream_with_config(
            || config.clone(),
            "notifications-disabled-trace",
            "notifications-disabled-session",
            true,
            "gpt-test",
            &review_payload(br#"{"input":"oversized request"}"#, false),
            "provider|POST|https://example.test/responses",
            false,
        )
        .await;

        assert_eq!(result, Ok(PreflightReviewOutcome::ContinueOnce));
        assert!(pending_reviews()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .all(|review| review.trace_id != "notifications-disabled-trace"));
    }

    #[test]
    fn healthy_usage_clears_an_armed_session_review() {
        let config = RequestHealthConfig {
            large_request_threshold_bytes: 64 * 1024,
            ..enabled_config()
        };
        let session_id = "health-recovery-session";
        for (trace, input_tokens) in [
            ("health-recovery-1", 100_000),
            ("health-recovery-2", 106_000),
            ("health-recovery-3", 113_000),
        ] {
            let mut body = json!({
                "input": [{"type": "message", "content": "x".repeat(70_000)}]
            });
            let mut request_context = context();
            request_context.trace_id = Some(trace);
            request_context.session_id = session_id;
            inspect_and_optimize(&mut body, &config, request_context).expect("diagnostic");
            let _ = record_usage_for_config(&config, trace, input_tokens, 0);
        }
        assert!(session_review_risks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id));

        let mut body = json!({
            "input": [{"type": "message", "content": "x".repeat(70_000)}]
        });
        let mut request_context = context();
        request_context.trace_id = Some("health-recovery-4");
        request_context.session_id = session_id;
        inspect_and_optimize(&mut body, &config, request_context).expect("diagnostic");
        assert!(record_usage_for_config(&config, "health-recovery-4", 120_000, 110_000).is_none());
        assert!(!session_review_risks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(session_id));
    }
}
