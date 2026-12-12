//! Shared terminal semantics for Codex protocol adapters.
//!
//! Transport closure is deliberately excluded from these decisions. Callers
//! must provide the upstream protocol's explicit terminal signal together
//! with the structured output they successfully decoded.

use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use std::cell::Cell;
use std::sync::OnceLock;

// Embedded into the renderer by codex_desktop.rs as well. Marker vocabulary,
// extraction paths, separators, and category precedence have one source.
pub(crate) const TERMINAL_ERROR_POLICY_JSON: &str = include_str!("terminal_error_policy.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalErrorCategory {
    code: String,
    markers: Vec<String>,
    serialized_markers: Option<Vec<String>>,
}

impl TerminalErrorCategory {
    fn matches(&self, summary: &[String], details: &[String]) -> bool {
        contains_marker(summary, &self.markers)
            || contains_marker(
                details,
                self.serialized_markers.as_deref().unwrap_or(&self.markers),
            )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TemporaryUsageLimitPolicy {
    category_code: String,
    usage_markers: Vec<String>,
    retry_error_paths: Vec<String>,
    deferred_error_codes: Vec<String>,
    standalone_deferred_error_codes: Vec<String>,
    period_limit_billing_type: String,
    retry_markers: Vec<String>,
    retry_denial_markers: Vec<String>,
    hard_limit_markers: Vec<String>,
    period_limit_markers: PeriodLimitMarkers,
    period_limit_blocking_markers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeriodLimitMarkers {
    daily: Vec<String>,
    weekly: Vec<String>,
    monthly: Vec<String>,
}

/// The reset window of a deferred usage limit.
///
/// This is one canonical vocabulary shared by every terminal/recovery consumer.
/// Before it existed, callers compared free-form strings and one runtime used
/// lowercase labels while the policy emitted capitalized ones, silently
/// discarding the period-specific error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsageLimitPeriod {
    Daily,
    Weekly,
    Monthly,
}

impl UsageLimitPeriod {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
            Self::Monthly => "Monthly",
        }
    }
}

impl std::fmt::Display for UsageLimitPeriod {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl PeriodLimitMarkers {
    fn periods(&self) -> [(UsageLimitPeriod, &[String]); 3] {
        [
            (UsageLimitPeriod::Daily, self.daily.as_slice()),
            (UsageLimitPeriod::Weekly, self.weekly.as_slice()),
            (UsageLimitPeriod::Monthly, self.monthly.as_slice()),
        ]
    }

    fn classify(&self, summary: &[String]) -> Option<UsageLimitPeriod> {
        self.periods()
            .into_iter()
            .find_map(|(period, markers)| contains_marker(summary, markers).then_some(period))
    }

    fn classify_notice(&self, statement: &str) -> Option<UsageLimitPeriod> {
        let limit = ["reached", "exceeded", "exhausted"]
            .into_iter()
            .find_map(|ending| statement.strip_suffix(ending))?;
        if !limit.ends_with("limit") {
            return None;
        }
        self.periods().into_iter().find_map(|(period, markers)| {
            markers
                .iter()
                .any(|marker| marker == statement || marker == limit)
                .then_some(period)
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NonRetryablePolicy {
    category_code: String,
    retryable_paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalErrorPolicy {
    schema_version: u8,
    ignored_separators: Vec<char>,
    summary_paths: Vec<String>,
    serialized_paths: Vec<String>,
    cancelled_events: Vec<String>,
    cancelled_code: String,
    temporary_usage_limit: TemporaryUsageLimitPolicy,
    non_retryable: NonRetryablePolicy,
    categories: Vec<TerminalErrorCategory>,
}

impl TerminalErrorPolicy {
    fn normalize(&self, value: &str) -> String {
        value
            .chars()
            .filter(|ch| !self.ignored_separators.contains(ch))
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    }

    fn summary(&self, payload: &Value) -> Vec<String> {
        #[cfg(test)]
        SUMMARY_SCAN_COUNT.with(|count| count.set(count.get() + 1));
        self.summary_paths
            .iter()
            .filter_map(|pointer| payload.pointer(pointer))
            .filter_map(Value::as_str)
            .map(|value| self.normalize(value))
            .collect()
    }

    fn details(&self, payload: &Value) -> Vec<String> {
        #[cfg(test)]
        DETAILS_SCAN_COUNT.with(|count| count.set(count.get() + 1));
        self.serialized_paths
            .iter()
            .filter_map(|pointer| payload.pointer(pointer))
            .map(|value| self.normalize(&value.to_string()))
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    static SUMMARY_SCAN_COUNT: Cell<usize> = const { Cell::new(0) };
    static DETAILS_SCAN_COUNT: Cell<usize> = const { Cell::new(0) };
}

fn contains_marker(values: &[String], markers: &[String]) -> bool {
    values
        .iter()
        .any(|value| markers.iter().any(|marker| value.contains(marker)))
}

struct TerminalPayloadContext {
    summary: Vec<String>,
    details: Vec<String>,
    retry_decision: Option<bool>,
}

impl TerminalPayloadContext {
    fn new(policy: &TerminalErrorPolicy, payload: &Value) -> Self {
        let summary = policy.summary(payload);
        let details = policy.details(payload);
        let retry_decision =
            explicit_retry_decision_from_policy_with_summary(policy, payload, &summary);
        Self {
            summary,
            details,
            retry_decision,
        }
    }
}

fn terminal_error_policy() -> &'static TerminalErrorPolicy {
    static POLICY: OnceLock<TerminalErrorPolicy> = OnceLock::new();
    POLICY.get_or_init(|| {
        let mut policy: TerminalErrorPolicy = serde_json::from_str(TERMINAL_ERROR_POLICY_JSON)
            .expect("embedded terminal-error policy must be valid");
        assert_eq!(
            policy.schema_version, 1,
            "unsupported terminal-error policy"
        );
        assert!(
            !policy.categories.is_empty()
                && !policy.cancelled_code.is_empty()
                && !policy.non_retryable.category_code.is_empty()
                && !policy.non_retryable.retryable_paths.is_empty(),
            "terminal-error policy must preserve permanent guards"
        );
        let mut categories = std::mem::take(&mut policy.categories);
        for category in &mut categories {
            assert!(
                !category.code.is_empty() && !category.markers.is_empty(),
                "terminal-error categories must contain a code and markers"
            );
            let markers: Vec<_> = category
                .markers
                .iter()
                .map(|marker| policy.normalize(marker))
                .collect();
            let serialized_markers = category.serialized_markers.as_ref().map(|markers| {
                markers
                    .iter()
                    .map(|marker| policy.normalize(marker))
                    .collect::<Vec<_>>()
            });
            assert!(
                markers.iter().all(|marker| !marker.is_empty())
                    && serialized_markers
                        .as_ref()
                        .is_none_or(|markers| !markers.is_empty()
                            && markers.iter().all(|marker| !marker.is_empty())),
                "terminal-error markers must not normalize to an empty string"
            );
            category.markers = markers;
            category.serialized_markers = serialized_markers;
        }
        policy.categories = categories;
        assert!(
            policy
                .categories
                .iter()
                .any(|category| category.code == policy.temporary_usage_limit.category_code)
                && !policy.temporary_usage_limit.retry_error_paths.is_empty(),
            "temporary usage-limit policy must preserve a permanent category"
        );
        let normalize_markers = |markers: &mut Vec<String>| {
            assert!(
                !markers.is_empty(),
                "temporary usage-limit markers are required"
            );
            for marker in markers {
                *marker = marker
                    .chars()
                    .filter(|ch| !policy.ignored_separators.contains(ch))
                    .map(|ch| ch.to_ascii_lowercase())
                    .collect();
                assert!(
                    !marker.is_empty(),
                    "temporary usage-limit markers must not be empty"
                );
            }
        };
        normalize_markers(&mut policy.temporary_usage_limit.usage_markers);
        normalize_markers(&mut policy.temporary_usage_limit.retry_markers);
        normalize_markers(&mut policy.temporary_usage_limit.retry_denial_markers);
        normalize_markers(&mut policy.temporary_usage_limit.hard_limit_markers);
        let period_markers = &mut policy.temporary_usage_limit.period_limit_markers;
        normalize_markers(&mut period_markers.daily);
        normalize_markers(&mut period_markers.weekly);
        normalize_markers(&mut period_markers.monthly);
        normalize_markers(&mut policy.temporary_usage_limit.period_limit_blocking_markers);
        policy
    })
}

/// Keep the provider's explicit retry decision while normalizing protocol
/// errors. Only canonical error fields participate; arbitrary request/debug
/// metadata and non-boolean flags do not become provider retry instructions.
/// A denial in any known envelope wins over a positive flag in another.
pub(crate) fn explicit_retry_decision(payload: &Value) -> Option<bool> {
    explicit_retry_decision_from_policy(terminal_error_policy(), payload)
}

fn explicit_retry_decision_from_policy(
    policy: &TerminalErrorPolicy,
    payload: &Value,
) -> Option<bool> {
    let summary = policy.summary(payload);
    explicit_retry_decision_from_policy_with_summary(policy, payload, &summary)
}

fn explicit_retry_decision_from_policy_with_summary(
    policy: &TerminalErrorPolicy,
    payload: &Value,
    summary: &[String],
) -> Option<bool> {
    let mut decision = None;
    for flag in policy
        .non_retryable
        .retryable_paths
        .iter()
        .filter_map(|pointer| payload.pointer(pointer))
        .filter_map(Value::as_bool)
    {
        if !flag {
            return Some(false);
        }
        decision = Some(true);
    }
    let text_denies_retry =
        contains_marker(summary, &policy.temporary_usage_limit.retry_denial_markers);
    if text_denies_retry {
        Some(false)
    } else {
        decision
    }
}

fn temporary_usage_limit_matches(policy: &TerminalErrorPolicy, payload: &Value) -> bool {
    let context = TerminalPayloadContext::new(policy, payload);
    temporary_usage_limit_matches_with_context(policy, payload, &context)
}

fn temporary_usage_limit_matches_with_context(
    policy: &TerminalErrorPolicy,
    payload: &Value,
    context: &TerminalPayloadContext,
) -> bool {
    if context.retry_decision == Some(false) {
        return false;
    }
    let rule = &policy.temporary_usage_limit;
    // Explicit refusal always wins over a positive substring such as `retry`
    // or `reset`, including a denial in a structured code or nested detail.
    if context
        .summary
        .iter()
        .chain(context.details.iter())
        .any(|value| {
            rule.retry_denial_markers
                .iter()
                .any(|marker| value.contains(marker))
        })
    {
        return false;
    }
    if context
        .summary
        .iter()
        .chain(context.details.iter())
        .any(|value| {
            rule.hard_limit_markers
                .iter()
                .any(|marker| value.contains(marker))
        })
    {
        return false;
    }
    // A retry hint about an overload must not make a separate quota error
    // eligible for automatic replay.
    rule.retry_error_paths
        .iter()
        .filter_map(|pointer| payload.pointer(pointer))
        .any(|error| {
            let message = error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str));
            let Some(message) = message.map(|message| policy.normalize(message)) else {
                return false;
            };
            rule.retry_markers
                .iter()
                .any(|marker| message.contains(marker))
                && (rule
                    .usage_markers
                    .iter()
                    .any(|marker| message.contains(marker))
                    || ["code", "type"].into_iter().any(|field| {
                        error
                            .get(field)
                            .and_then(Value::as_str)
                            .is_some_and(|value| {
                                let value = policy.normalize(value);
                                rule.usage_markers
                                    .iter()
                                    .any(|marker| value.contains(marker))
                            })
                    }))
        })
}

/// Map a decoded terminal payload to one stable category shared by reconnect
/// and Desktop continuation boundaries. The callers can still choose their
/// protocol-specific wire message while this function owns marker precedence.
pub(crate) fn terminal_error_code(event_name: &str, payload: &Value) -> Option<&'static str> {
    let policy = terminal_error_policy();
    let context = TerminalPayloadContext::new(policy, payload);
    terminal_error_code_with_context(policy, event_name, payload, &context)
}

fn terminal_error_code_with_context(
    policy: &'static TerminalErrorPolicy,
    event_name: &str,
    payload: &Value,
    context: &TerminalPayloadContext,
) -> Option<&'static str> {
    if policy
        .cancelled_events
        .iter()
        .any(|event| event == event_name)
    {
        return Some(&policy.cancelled_code);
    }
    // Keep fields separate: joining an unrelated code and message must not
    // manufacture a permanent marker across their boundary.
    // Preserve the renderer's conservative guards for nested error details and
    // keys. JSON punctuation keeps separate fields from forming new markers.
    let temporary_usage_limit =
        temporary_usage_limit_matches_with_context(policy, payload, context);
    let category = policy
        .categories
        .iter()
        .find(|category| {
            // Both runtimes use the shared order. Specific permission evidence
            // wins over quota, while a generic policy label alone does not.
            !(temporary_usage_limit && category.code == policy.temporary_usage_limit.category_code)
                && category.matches(&context.summary, &context.details)
        })
        .map(|category| category.code.as_str());
    // Preserve the established auth/quota/cancellation reason priority while
    // still stopping unrecognized server errors that explicitly forbid retry.
    category.or_else(|| {
        (context.retry_decision == Some(false))
            .then_some(policy.non_retryable.category_code.as_str())
    })
}

#[derive(Clone, Copy)]
pub(crate) enum TerminalContinuationExclusion {
    Cancelled,
    Pending,
}

impl TerminalContinuationExclusion {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Pending => "response_pending",
        }
    }

    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Cancelled => "The upstream response was cancelled.",
            Self::Pending => "The upstream response outcome is still unknown.",
        }
    }
}

/// Keep this separate from automatic retry precedence: mixed auth, failure,
/// or cancellation evidence must not hide an unknown upstream outcome.
pub(crate) fn terminal_continuation_exclusion(
    event_name: &str,
    payload: &Value,
) -> Option<TerminalContinuationExclusion> {
    let policy = terminal_error_policy();
    let summary = policy.summary(payload);
    if summary.iter().any(|value| {
        matches!(
            value.as_str(),
            "ccswitchresponsepending" | "ccswitchresponseresultunknown"
        )
    }) || policy
        .categories
        .iter()
        .find(|category| category.code == "response_pending")
        .is_some_and(|category| category.matches(&summary, &policy.details(payload)))
    {
        return Some(TerminalContinuationExclusion::Pending);
    }

    let is_cancel_event = |event: &str| policy.cancelled_events.iter().any(|name| name == event);
    if is_cancel_event(event_name)
        || payload
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(is_cancel_event)
    {
        return Some(TerminalContinuationExclusion::Cancelled);
    }

    summary
        .iter()
        .any(|value| {
            value == &policy.cancelled_code
                || matches!(value.as_str(), "canceled" | "aborted" | "aborterror")
                || [
                    "usercancel",
                    "userabort",
                    "userinterrupt",
                    "userstop",
                    "userchangedorstopped",
                    "turnwascancelled",
                    "turnwascanceled",
                    "turnwasaborted",
                    "turnwasinterrupted",
                    "turnwasstopped",
                    "cancelledbytheuser",
                    "canceledbytheuser",
                    "abortedbytheuser",
                    "interruptedbytheuser",
                    "stoppedbytheuser",
                ]
                .iter()
                .any(|marker| value.contains(marker))
                || matches!(
                    value.as_str(),
                    "turncancelled"
                        | "turncanceled"
                        | "turnaborted"
                        | "turninterrupted"
                        | "turnstopped"
                )
        })
        .then_some(TerminalContinuationExclusion::Cancelled)
}

pub(crate) fn terminal_excludes_manual_continuation(event_name: &str, payload: &Value) -> bool {
    terminal_continuation_exclusion(event_name, payload).is_some()
}

/// Keep authoritative terminal evidence when an adapter collapses the original
/// envelope into one `response.error` object. Ordinary error fields supplied by
/// the adapter survive unchanged unless flattening would lose the terminal class.
pub(crate) fn preserve_responses_terminal_error(
    event_name: &str,
    payload: &Value,
    mut converted: Value,
) -> Value {
    if let Some(exclusion) = terminal_continuation_exclusion(event_name, payload) {
        return serde_json::json!({
            "type": exclusion.code(),
            "code": exclusion.code(),
            "message": exclusion.message(),
            "retryable": false,
        });
    }
    // Only canonical retry metadata survives the conversion. A refusal wins
    // over a conflicting true anywhere in the original error envelope.
    let retryable = explicit_retry_decision(payload);
    if let Some(retryable) = retryable {
        converted["retryable"] = Value::Bool(retryable);
    }
    let Some(
        code @ ("authentication_error"
        | "permission_denied"
        | "insufficient_quota"
        | "context_length_exceeded"
        | "invalid_request_error"),
    ) = terminal_error_code(event_name, payload)
    else {
        return converted;
    };
    let mut projected = serde_json::json!({"response":{"error": converted}});
    let category_matches = terminal_error_code("response.failed", &projected) == Some(code);
    if code == "insufficient_quota" {
        // The quota class itself vetoes replay. Do not manufacture an explicit
        // retry refusal: that would conflate ambiguous billing with a known
        // usage limit or grant a manual ticket for an otherwise ambiguous reply.
        let facts = usage_limit_facts(event_name, payload);
        let period = facts.period;
        let deferred = facts.is_deferred();
        let projected_facts = usage_limit_facts("response.failed", &projected);
        if category_matches
            && period == projected_facts.period
            && deferred == projected_facts.is_deferred()
        {
            return projected["response"]["error"].take();
        }
        let (code, message) = match period {
            Some(period) => (
                "usage_limit_reached",
                format!("{} usage limit reached.", period.as_str()),
            ),
            None if deferred => (
                "usage_limit_reached",
                "The upstream usage limit was reached.".to_owned(),
            ),
            None => (
                code,
                "The upstream provider has no usable quota.".to_owned(),
            ),
        };
        let mut error = serde_json::json!({"type": code, "code": code, "message": message});
        if retryable == Some(false) {
            error["retryable"] = Value::Bool(false);
        }
        return error;
    }
    if category_matches {
        return projected["response"]["error"].take();
    }
    serde_json::json!({
        "type": code,
        "code": code,
        "message": "The upstream provider rejected the request.",
        "retryable": false,
    })
}

/// The canonical narrow exception is shared by safe capacity replay and
/// Desktop continuation. Other permanent categories always keep precedence.
pub(crate) fn is_retryable_usage_limit_payload(payload: &Value) -> bool {
    temporary_usage_limit_matches(terminal_error_policy(), payload)
        && terminal_error_code("response.failed", payload).is_none()
}

/// Detect usage-limit evidence independently of retryability. Explicit provider
/// denials must still be recognized at the forwarding boundary so an adapter
/// cannot replace the body with a transient-looking error and reopen recovery.
pub(crate) fn has_usage_limit_evidence(payload: &Value) -> bool {
    let policy = terminal_error_policy();
    let context = TerminalPayloadContext::new(policy, payload);
    context
        .summary
        .iter()
        .chain(context.details.iter())
        .any(|value| {
            policy
                .temporary_usage_limit
                .usage_markers
                .iter()
                .any(|marker| value.contains(marker))
        })
}
/// A hard daily/weekly/monthly usage limit cannot be replayed automatically,
/// but it still identifies a failed Desktop turn that the user may continue
/// after switching providers or waiting for the quota reset. Keep this
/// predicate alongside the terminal policy so the manual continuation path
/// uses the same marker vocabulary and precedence as retry classification.
pub(crate) fn deferred_usage_limit_period(
    event_name: &str,
    payload: &Value,
) -> Option<UsageLimitPeriod> {
    let policy = terminal_error_policy();
    let context = TerminalPayloadContext::new(policy, payload);
    deferred_usage_limit_period_with_context(policy, event_name, payload, &context)
}

fn deferred_usage_limit_period_with_context(
    policy: &TerminalErrorPolicy,
    event_name: &str,
    payload: &Value,
    context: &TerminalPayloadContext,
) -> Option<UsageLimitPeriod> {
    if policy
        .cancelled_events
        .iter()
        .any(|event| event == event_name)
    {
        return None;
    }
    deferred_usage_limit_period_for_payload_with_context(policy, payload, context)
        .or_else(|| deferred_usage_limit_period_in_output(policy, event_name, payload, context))
}

/// A provider may return its exact usage-limit code without a reset hint.
/// This is enough for manual recovery when the request already has an exact
/// Desktop binding. Keep the automatic retry policy separate.
#[cfg(test)]
pub(crate) fn is_deferred_usage_limit(event_name: &str, payload: &Value) -> bool {
    let policy = terminal_error_policy();
    let context = TerminalPayloadContext::new(policy, payload);
    let period = deferred_usage_limit_period_with_context(policy, event_name, payload, &context);
    is_deferred_usage_limit_with_context(event_name, payload, period, &context)
}

fn is_deferred_usage_limit_with_context(
    event_name: &str,
    payload: &Value,
    period: Option<UsageLimitPeriod>,
    context: &TerminalPayloadContext,
) -> bool {
    if period.is_some() {
        return true;
    }
    let policy = terminal_error_policy();
    let rule = &policy.temporary_usage_limit;
    let errors = rule
        .retry_error_paths
        .iter()
        .filter_map(|path| payload.pointer(path))
        .map(|error| (error.get("code"), error.get("type")));
    let matches_code = |value: &Value, codes: &[String]| {
        value
            .as_str()
            .is_some_and(|value| codes.iter().any(|code| code == value))
    };
    let typed_error = errors.clone().any(|(code, kind)| match (code, kind) {
        (Some(code), Some(kind)) => {
            matches_code(code, &rule.deferred_error_codes)
                && matches_code(kind, &rule.deferred_error_codes)
        }
        (Some(field), None) | (None, Some(field)) => {
            matches_code(field, &rule.deferred_error_codes)
        }
        (None, None) => false,
    });
    let exact_usage_limit_code = errors.clone().any(|(code, kind)| {
        [code, kind]
            .into_iter()
            .flatten()
            .any(|field| matches_code(field, &rule.standalone_deferred_error_codes))
    });
    if !typed_error && !exact_usage_limit_code {
        return false;
    }
    let terminal_code = terminal_error_code_with_context(policy, event_name, payload, context);
    let safe_typed_code =
        typed_error && terminal_code.is_none_or(|code| code == rule.category_code.as_str());
    let safe_exact_code = exact_usage_limit_code
        && terminal_code.is_none_or(|code| code == rule.category_code.as_str());
    (safe_typed_code || safe_exact_code)
        && context.retry_decision != Some(false)
        && [&context.summary, &context.details].iter().all(|values| {
            !contains_marker(values, &rule.hard_limit_markers)
                && !contains_marker(values, &rule.retry_denial_markers)
                && !contains_marker(values, &rule.period_limit_blocking_markers)
                && !policy.categories.iter().any(|category| {
                    category.code != rule.category_code && category.matches(values, values)
                })
        })
}

/// One canonical fact set for a terminal payload.
///
/// Callers used to call the same predicates independently and in a different
/// order, which made precedence easy to get wrong. Each decision boundary now
/// reads one fact set, and period classification is shared within that set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageLimitFacts {
    /// Exact reset window when a period notice was recognized.
    pub(crate) period: Option<UsageLimitPeriod>,
    /// Temporary limit with an explicit retry/reset window.
    pub(crate) temporary: bool,
    /// Typed/deferred limit without a period notice.
    pub(crate) deferred_typed: bool,
    /// Provider's explicit retry decision, when present.
    pub(crate) retry_decision: Option<bool>,
}

impl UsageLimitFacts {
    pub(crate) fn is_deferred(self) -> bool {
        self.period.is_some() || self.deferred_typed
    }
}

pub(crate) fn usage_limit_facts(event_name: &str, payload: &Value) -> UsageLimitFacts {
    let policy = terminal_error_policy();
    let context = TerminalPayloadContext::new(policy, payload);
    let period = deferred_usage_limit_period_with_context(policy, event_name, payload, &context);
    UsageLimitFacts {
        period,
        temporary: temporary_usage_limit_matches_with_context(policy, payload, &context)
            && terminal_error_code_with_context(policy, "response.failed", payload, &context)
                .is_none(),
        deferred_typed: is_deferred_usage_limit_with_context(event_name, payload, period, &context),
        retry_decision: context.retry_decision,
    }
}

fn deferred_usage_limit_period_in_output(
    policy: &TerminalErrorPolicy,
    event_name: &str,
    payload: &Value,
    context: &TerminalPayloadContext,
) -> Option<UsageLimitPeriod> {
    let status = payload.pointer("/response/status").and_then(Value::as_str);
    if !matches!(
        (event_name, status),
        ("response.completed", Some("completed")) | ("response.failed", Some("failed") | None)
    ) {
        return None;
    }
    // Some gateways place the quota notice in a single final assistant
    // message. A structured error takes precedence, even if its code is new.
    let [message] = payload.pointer("/response/output")?.as_array()?.as_slice() else {
        return None;
    };
    if message.get("type").and_then(Value::as_str) != Some("message")
        || message
            .get("role")
            .is_some_and(|role| role.as_str() != Some("assistant"))
    {
        return None;
    }
    let [part] = message.get("content")?.as_array()?.as_slice() else {
        return None;
    };
    let text = match part.get("type").and_then(Value::as_str)? {
        "output_text" => part.get("text"),
        "refusal" => part.get("refusal"),
        _ => None,
    }?
    .as_str()?;
    // The supported notices fit in two short clauses. Skip long replies
    // without scanning or normalizing them as error text.
    if text.len() > 256 {
        return None;
    }
    let text = text.trim();
    let (statement, suffix) = text.split_once(['.', ';']).unwrap_or((text, ""));
    let period = policy
        .temporary_usage_limit
        .period_limit_markers
        .classify_notice(&policy.normalize(statement))?;
    let suffix = suffix.trim().trim_end_matches('.');
    let is_notice = ["", "Please try again later", "Please retry later"]
        .iter()
        .any(|notice| suffix.eq_ignore_ascii_case(notice))
        || suffix.eq_ignore_ascii_case(&format!(
            "The upstream provider's {} Codex allowance is exhausted",
            period.as_str()
        ));
    (is_notice
        && ![
            "/response/error",
            "/response/incomplete_details",
            "/error",
            "/code",
            "/message",
        ]
        .iter()
        .filter_map(|pointer| payload.pointer(pointer))
        .any(|field| !field.is_null())
        && context.retry_decision != Some(false))
    .then_some(period)
}

fn deferred_usage_limit_period_for_payload_with_context(
    policy: &TerminalErrorPolicy,
    payload: &Value,
    context: &TerminalPayloadContext,
) -> Option<UsageLimitPeriod> {
    let rule = &policy.temporary_usage_limit;
    let period = rule.period_limit_markers.classify(&context.summary)?;
    // Some providers use billing_error as a label for a resettable allowance.
    // Exempt only the type field of an exact period notice. Other errors and
    // every other field on the same error still participate in the vetoes.
    let billing_notice_paths: Vec<_> = rule
        .retry_error_paths
        .iter()
        .filter(|path| {
            let Some(error) = payload.pointer(path) else {
                return false;
            };
            error.get("type").and_then(Value::as_str) == Some(&rule.period_limit_billing_type)
                && error
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| {
                        message.len() <= 256
                            && rule
                                .period_limit_markers
                                .classify_notice(&policy.normalize(message))
                                .is_some()
                    })
        })
        .collect();
    let summary = if billing_notice_paths.is_empty() {
        context.summary.clone()
    } else {
        policy
            .summary_paths
            .iter()
            .filter(|path| {
                !path.strip_suffix("/type").is_some_and(|parent| {
                    billing_notice_paths.iter().any(|notice| *notice == parent)
                })
            })
            .filter_map(|path| payload.pointer(path).and_then(Value::as_str))
            .map(|value| policy.normalize(value))
            .collect()
    };
    if contains_marker(&summary, &rule.period_limit_blocking_markers)
        || context.retry_decision == Some(false)
    {
        return None;
    }
    let details = if billing_notice_paths.is_empty() {
        context.details.clone()
    } else {
        policy
            .serialized_paths
            .iter()
            .filter_map(|path| {
                let value = payload.pointer(path)?;
                Some(if billing_notice_paths.contains(&path) {
                    value
                        .as_object()?
                        .iter()
                        .filter(|(key, _)| key.as_str() != "type")
                        .map(|(key, value)| policy.normalize(&format!("{key}:{value}")))
                        .collect::<Vec<_>>()
                } else {
                    vec![policy.normalize(&value.to_string())]
                })
            })
            .flatten()
            .collect()
    };
    (!contains_marker(&details, &rule.period_limit_blocking_markers)
        && !contains_marker(&details, &rule.retry_denial_markers)
        && !policy.categories.iter().any(|category| {
            category.code != rule.category_code && category.matches(&summary, &details)
        }))
    .then_some(period)
}

/// Apply the same terminal policy to structured provider errors and plaintext
/// gateway responses. HTTP 429/5xx must not turn a quota or authentication
/// rejection into a transient failure merely because its body is not JSON.
#[allow(dead_code)]
pub(crate) fn terminal_error_code_from_body(body: &str) -> Option<&'static str> {
    terminal_error_code("response.failed", &terminal_error_payload(body))
}

pub(crate) fn terminal_error_payload(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_owned()))
}

/// Shared transient HTTP statuses for stream reconnection and a new Desktop
/// continuation. A permanent error body always takes precedence at callers.
pub(crate) fn http_error_status_is_retryable(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ChatTerminalEvidence {
    pub(crate) has_final_message: bool,
    pub(crate) valid_tool_calls: usize,
    pub(crate) dropped_tool_calls: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalDisposition {
    Completed,
    Incomplete { reason: &'static str },
    Failed { code: &'static str, message: String },
}

impl TerminalDisposition {
    pub(crate) fn status(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete { .. } => "incomplete",
            Self::Failed { .. } => "failed",
        }
    }
}

pub(crate) fn classify_chat_terminal(
    finish_reason: Option<&str>,
    evidence: ChatTerminalEvidence,
) -> TerminalDisposition {
    match finish_reason {
        Some("length") => TerminalDisposition::Incomplete {
            reason: "max_output_tokens",
        },
        Some("content_filter") => TerminalDisposition::Incomplete {
            reason: "content_filter",
        },
        Some(reason @ ("tool_calls" | "function_call")) => {
            if evidence.dropped_tool_calls > 0 {
                TerminalDisposition::Failed {
                    code: "upstream_tool_call_dropped",
                    message: format!(
                        "Upstream returned {} structurally incomplete tool call(s); the turn cannot complete after dropping requested actions",
                        evidence.dropped_tool_calls
                    ),
                }
            } else if evidence.valid_tool_calls > 0 {
                TerminalDisposition::Completed
            } else {
                TerminalDisposition::Failed {
                    code: "upstream_tool_call_missing",
                    message: format!(
                        "Upstream finish_reason={reason} did not include a complete tool call"
                    ),
                }
            }
        }
        Some("stop") => {
            if evidence.dropped_tool_calls > 0 {
                TerminalDisposition::Failed {
                    code: "upstream_tool_call_dropped",
                    message: format!(
                        "Upstream returned {} structurally incomplete tool call(s); the turn cannot complete after dropping requested actions",
                        evidence.dropped_tool_calls
                    ),
                }
            } else if evidence.has_final_message || evidence.valid_tool_calls > 0 {
                TerminalDisposition::Completed
            } else {
                TerminalDisposition::Failed {
                    code: "upstream_final_output_missing",
                    message: "Upstream finish_reason=stop did not include a final output message or complete tool call"
                        .to_string(),
                }
            }
        }
        None => TerminalDisposition::Failed {
            code: "upstream_finish_reason_missing",
            message: "Upstream Chat Completions response ended without finish_reason".to_string(),
        },
        Some(reason) => TerminalDisposition::Failed {
            code: "upstream_finish_reason_unknown",
            message: format!("Upstream returned unknown finish_reason={reason}"),
        },
    }
}

pub(crate) fn chat_tool_arguments_are_complete(arguments: Option<&Value>) -> bool {
    match arguments {
        None => true,
        Some(Value::String(arguments)) => streamed_tool_arguments_are_complete(arguments),
        Some(Value::Null) => false,
        Some(_) => true,
    }
}

pub(crate) fn streamed_tool_arguments_are_complete(arguments: &str) -> bool {
    let arguments = arguments.trim();
    arguments.is_empty() || serde_json::from_str::<Value>(arguments).is_ok()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NativeResponsesEvidence {
    pub(crate) has_final_message: bool,
    pub(crate) has_compaction_output: bool,
    pub(crate) valid_tool_calls: usize,
    pub(crate) dropped_tool_calls: usize,
}

impl NativeResponsesEvidence {
    pub(crate) fn observe_event(&mut self, event_name: &str, payload: &Value) {
        match event_name {
            "response.output_text.delta" | "response.output_text.done" => {
                self.has_final_message |= payload
                    .get(if event_name.ends_with(".delta") {
                        "delta"
                    } else {
                        "text"
                    })
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty());
            }
            "response.refusal.delta" | "response.refusal.done" => {
                self.has_final_message |= payload
                    .get(if event_name.ends_with(".delta") {
                        "delta"
                    } else {
                        "refusal"
                    })
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty());
            }
            "response.output_item.done" => {
                if let Some(item) = payload.get("item") {
                    self.observe_output_item(item);
                }
            }
            "response.completed" => {
                if let Some(response) = payload.get("response") {
                    self.observe_response_output(response);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn observe_response_output(&mut self, response: &Value) {
        if let Some(output) = response.get("output").and_then(Value::as_array) {
            for item in output {
                self.observe_output_item(item);
            }
        }
    }

    fn observe_output_item(&mut self, item: &Value) {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                self.has_final_message |= item
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|content| content.iter().any(is_nonempty_final_content));
            }
            Some("compaction") => {
                self.has_compaction_output |= is_nonempty_string(item.get("encrypted_content"));
            }
            Some(item_type)
                if matches!(item_type, "video_metadata_call" | "video_read_call")
                    && item.get("execution").and_then(Value::as_str) == Some("server") => {}
            Some(item_type) if is_client_tool_call_type(item_type) => {
                if is_complete_client_tool_call(item_type, item) {
                    self.valid_tool_calls += 1;
                } else {
                    self.dropped_tool_calls += 1;
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NativeResponsesTerminalDisposition {
    Completed,
    Incomplete,
    Failed,
    ProtocolError { code: &'static str, message: String },
}

pub(crate) fn classify_native_responses_terminal(
    event_name: &str,
    payload: &Value,
    evidence: NativeResponsesEvidence,
) -> Option<NativeResponsesTerminalDisposition> {
    let response_status = payload.pointer("/response/status").and_then(Value::as_str);

    match event_name {
        "response.completed" => Some(classify_completed_native_response(
            response_status,
            evidence,
        )),
        "response.incomplete" => {
            if response_status.is_some_and(|status| status != "incomplete") {
                Some(NativeResponsesTerminalDisposition::ProtocolError {
                    code: "upstream_terminal_status_mismatch",
                    message: format!(
                        "Upstream response.incomplete carried status={}",
                        response_status.unwrap_or("missing")
                    ),
                })
            } else {
                Some(NativeResponsesTerminalDisposition::Incomplete)
            }
        }
        "response.failed" => {
            if response_status.is_some_and(|status| status != "failed") {
                Some(NativeResponsesTerminalDisposition::ProtocolError {
                    code: "upstream_terminal_status_mismatch",
                    message: format!(
                        "Upstream response.failed carried status={}",
                        response_status.unwrap_or("missing")
                    ),
                })
            } else {
                Some(NativeResponsesTerminalDisposition::Failed)
            }
        }
        "error" | "response.error" | "response.cancelled" | "response.canceled"
        | "response.aborted" => Some(NativeResponsesTerminalDisposition::Failed),
        _ => None,
    }
}

pub(crate) fn classify_completed_native_response(
    response_status: Option<&str>,
    evidence: NativeResponsesEvidence,
) -> NativeResponsesTerminalDisposition {
    if response_status != Some("completed") {
        return NativeResponsesTerminalDisposition::ProtocolError {
            code: "upstream_terminal_status_mismatch",
            message: format!(
                "Upstream response.completed carried status={}",
                response_status.unwrap_or("missing")
            ),
        };
    }
    if evidence.dropped_tool_calls > 0 {
        return NativeResponsesTerminalDisposition::ProtocolError {
            code: "upstream_tool_call_dropped",
            message: format!(
                "Upstream response.completed included {} structurally incomplete client tool call(s); the turn cannot complete after dropping requested actions",
                evidence.dropped_tool_calls
            ),
        };
    }
    if evidence.has_final_message || evidence.has_compaction_output || evidence.valid_tool_calls > 0
    {
        NativeResponsesTerminalDisposition::Completed
    } else {
        NativeResponsesTerminalDisposition::ProtocolError {
            code: "upstream_final_output_missing",
            message: "Upstream response.completed did not include final output text, refusal, compaction output, or a complete client tool call".to_string(),
        }
    }
}

fn is_nonempty_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn is_nonempty_final_content(content: &Value) -> bool {
    match content.get("type").and_then(Value::as_str) {
        Some("output_text") => is_nonempty_string(content.get("text")),
        Some("refusal") => is_nonempty_string(content.get("refusal")),
        _ => false,
    }
}

fn is_client_tool_call_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "apply_patch_call"
            | "clock_call"
            | "computer_call"
            | "function_call"
            | "mcp_call"
            | "program"
            | "custom_tool_call"
            | "tool_search_call"
            | "local_shell_call"
            | "shell_call"
            | "video_metadata_call"
            | "video_read_call"
    )
}

fn is_complete_client_tool_call(item_type: &str, item: &Value) -> bool {
    let status_is_usable = item
        .get("status")
        .and_then(Value::as_str)
        .is_none_or(|status| status == "completed");
    let has_call_identity = match item_type {
        "mcp_call" => is_nonempty_string(item.get("id")),
        _ => is_nonempty_string(item.get("call_id")),
    };
    if !status_is_usable || !has_call_identity {
        return false;
    }

    match item_type {
        "apply_patch_call" => item.get("operation").is_some_and(Value::is_object),
        "clock_call" => {
            is_nonempty_string(item.get("id")) && is_nonempty_string(item.get("call_id"))
        }
        "computer_call" => {
            item.get("action").is_some_and(Value::is_object)
                || item.get("actions").is_some_and(Value::is_array)
        }
        "function_call" => {
            is_nonempty_string(item.get("name"))
                && item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .is_some_and(|arguments| {
                        !arguments.trim().is_empty()
                            && streamed_tool_arguments_are_complete(arguments)
                    })
        }
        "mcp_call" => {
            is_nonempty_string(item.get("name"))
                && is_nonempty_string(item.get("server_label"))
                && item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .is_some_and(|arguments| {
                        !arguments.trim().is_empty()
                            && streamed_tool_arguments_are_complete(arguments)
                    })
        }
        "program" => {
            is_nonempty_string(item.get("id"))
                && is_nonempty_string(item.get("call_id"))
                && is_nonempty_string(item.get("code"))
                && is_nonempty_string(item.get("fingerprint"))
        }
        "custom_tool_call" => {
            is_nonempty_string(item.get("name")) && is_nonempty_string(item.get("input"))
        }
        "tool_search_call" => {
            item.get("execution").and_then(Value::as_str) == Some("client")
                && item
                    .get("arguments")
                    .is_some_and(|arguments| !arguments.is_null())
        }
        "local_shell_call" | "shell_call" => {
            item.get("action").is_some_and(|action| action.is_object())
        }
        "video_metadata_call" | "video_read_call" => {
            item.get("execution").and_then(Value::as_str) == Some("client")
                && is_nonempty_string(item.get("id"))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hard_quota_preservation_overrides_nested_retryable_capacity() {
        let capacity = json!({
            "code": "overloaded_error",
            "message": "Model is at capacity. Please try again later.",
            "retryable": true
        });
        for (code, message, period, deferred, retryable) in [
            ("insufficient_quota", "Quota exhausted", None, false, None),
            (
                "usage_limit_reached",
                "Weekly usage limit reached",
                Some(UsageLimitPeriod::Weekly),
                true,
                None,
            ),
            (
                "USAGE_LIMIT_EXCEEDED",
                "Usage limit reached",
                None,
                true,
                None,
            ),
            (
                "insufficient_quota",
                "Quota exhausted; do not retry",
                None,
                false,
                Some(false),
            ),
        ] {
            let payload = json!({"code": code, "message": message, "error": capacity});
            assert_eq!(
                terminal_error_code("error", &payload),
                Some("insufficient_quota"),
                "{payload}"
            );
            assert!(!is_retryable_usage_limit_payload(&payload), "{payload}");
            let projected = json!({"response": {"error": preserve_responses_terminal_error(
                "error", &payload, capacity.clone(),
            )}});
            assert_eq!(
                terminal_error_code("response.failed", &projected),
                Some("insufficient_quota")
            );
            assert_eq!(
                deferred_usage_limit_period("response.failed", &projected),
                period
            );
            assert_eq!(
                is_deferred_usage_limit("response.failed", &projected),
                deferred
            );
            assert_eq!(explicit_retry_decision(&projected), retryable);
            assert!(!is_retryable_usage_limit_payload(&projected));
        }
    }

    #[test]
    fn temporary_usage_limit_keeps_its_retryable_payload_when_flattened() {
        let error = json!({
            "type": "usage_limit_reached",
            "message": "Usage limit reached. Please retry later.",
            "retryable": true
        });
        let payload = json!({"error": error});
        let converted = preserve_responses_terminal_error("error", &payload, error.clone());
        assert_eq!(converted, error);
        assert!(is_retryable_usage_limit_payload(
            &json!({"response": {"error": converted}})
        ));
    }

    #[test]
    fn manual_continuation_excludes_cancellation_and_unknown_results_only() {
        for (event, payload, expected) in [
            (
                "response.cancelled",
                json!({"error":{"code":"usage_limit_reached"}}),
                true,
            ),
            (
                "response.failed",
                json!({"response":{"status":"aborted","error":{"code":"authentication_error"}}}),
                true,
            ),
            (
                "error",
                json!({"type":"response.canceled","error":{"code":"insufficient_quota"}}),
                true,
            ),
            ("error", json!({"error":{"code":"cancelled"}}), true),
            (
                "error",
                json!({"error":{"code":"AbortError","message":"This operation was aborted"}}),
                true,
            ),
            (
                "response.failed",
                json!({"error":{"code":"authentication_error","message":"The user cancelled the request"}}),
                true,
            ),
            (
                "response.failed",
                json!({"error":{"code":"permission_denied","message":"The turn was stopped by the user"}}),
                true,
            ),
            (
                "response.incomplete",
                json!({"response":{"incomplete_details":{"reason":"turn_interrupted"}}}),
                true,
            ),
            (
                "error",
                json!({"error":{"type":"permission_denied","code":"response.pending"}}),
                true,
            ),
            (
                "error",
                json!({"error":{"code":"cc_switch_response_result_unknown"}}),
                true,
            ),
            (
                "response.failed",
                json!({"error":{"code":"authentication_error","message":"Sign in again"}}),
                false,
            ),
            (
                "response.failed",
                json!({"error":{"code":"permission_denied","message":"Request rejected","retryable":false}}),
                false,
            ),
            (
                "response.failed",
                json!({"error":{"code":"usage_limit_reached","message":"Please retry later"}}),
                false,
            ),
            (
                "response.failed",
                json!({"error":{"code":"stream_error","message":"The connection reset before completion"}}),
                false,
            ),
            (
                "response.failed",
                json!({"error":{"code":"upstream_transport_aborted","message":"The connection was aborted during reconnect"}}),
                false,
            ),
            (
                "response.failed",
                json!({"request":{"status":"cancelled"},"output_text":"The user stopped the turn"}),
                false,
            ),
        ] {
            assert_eq!(
                terminal_excludes_manual_continuation(event, &payload),
                expected,
                "{event}: {payload}"
            );
        }
    }

    #[test]
    fn embedded_period_limit_requires_a_standalone_quota_notice() {
        let completed = |content| {
            json!({"response": {
                "status": "completed",
                "output": [{"type": "message", "role": "assistant", "content": content}]
            }})
        };
        for (text, expected) in [
            (
                "Daily usage limit reached. Please try again later.",
                Some(UsageLimitPeriod::Daily),
            ),
            (
                "Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.",
                Some(UsageLimitPeriod::Daily),
            ),
            ("Weekly limit exceeded.", Some(UsageLimitPeriod::Weekly)),
            ("Monthly usage limit reached; please retry later", Some(UsageLimitPeriod::Monthly)),
            ("The code emits 'Daily usage limit reached.'", None),
            ("\"Daily usage limit reached.\"", None),
            ("Daily usage limit reached. I updated the error message.", None),
            ("Daily usage limit reached is the text of the banner.", None),
            ("Daily usage limit reached? Here's what you can do.", None),
            ("Daily usage limit was never reached.", None),
        ] {
            let response = completed(json!([{"type": "output_text", "text": text}]));
            assert_eq!(
                deferred_usage_limit_period("response.completed", &response),
                expected,
                "{text}"
            );
        }

        let response = completed(json!([
            {"type": "output_text", "text": "Daily usage limit reached."},
            {"type": "output_text", "text": "I updated the banner."}
        ]));
        assert_eq!(
            deferred_usage_limit_period("response.completed", &response),
            None
        );

        let response = completed(json!([{
            "type": "output_text",
            "text": format!("{}Daily usage limit reached.", " ".repeat(256))
        }]));
        assert_eq!(
            deferred_usage_limit_period("response.completed", &response),
            None
        );
    }

    #[test]
    fn embedded_period_limit_yields_to_authoritative_terminal_errors() {
        let failed = json!({"response": {
            "status": "failed",
            "error": null,
            "output": [{
                "type": "message",
                "content": [{"type": "refusal", "refusal": "Monthly usage limit exceeded."}]
            }]
        }});
        assert_eq!(
            deferred_usage_limit_period("response.failed", &failed),
            Some(UsageLimitPeriod::Monthly)
        );

        for error in [
            json!({"code": "invalid_api_key"}),
            json!({"code": "upstream_validation_failed"}),
            json!({"message": "Daily usage limit reached", "retryable": false}),
        ] {
            let mut response = failed.clone();
            response["response"]["error"] = error;
            assert_eq!(
                deferred_usage_limit_period("response.failed", &response),
                None
            );
        }

        let mut response = failed.clone();
        response["retryable"] = json!(false);
        assert_eq!(
            deferred_usage_limit_period("response.failed", &response),
            None
        );
        assert_eq!(
            deferred_usage_limit_period("response.cancelled", &failed),
            None
        );
    }

    #[test]
    fn retryable_http_statuses_are_shared_by_reconnect_and_continuation() {
        for status in [408, 425, 429, 500, 502, 503, 504, 599] {
            assert!(http_error_status_is_retryable(status), "HTTP {status}");
        }
        for status in [200, 400, 401, 402, 403, 404, 409, 422, 499, 600] {
            assert!(!http_error_status_is_retryable(status), "HTTP {status}");
        }
    }

    #[test]
    fn terminal_error_body_uses_shared_policy_for_json_and_plaintext() {
        for (body, expected) in [
            ("Daily quota exhausted", Some("insufficient_quota")),
            ("Daily usage limit reached", Some("insufficient_quota")),
            ("Billing payment required", Some("insufficient_quota")),
            ("Token expired", Some("authentication_error")),
            ("Permission denied", Some("permission_denied")),
            ("Context length exceeded", Some("context_length_exceeded")),
            (
                r#"{"error":{"code":"daily_limit","message":"redacted rejection"}}"#,
                Some("insufficient_quota"),
            ),
            (
                r#"{"response":{"error":{"code":"token_expired"}}}"#,
                Some("authentication_error"),
            ),
            (r#""Daily quota exhausted""#, Some("insufficient_quota")),
            ("Our servers are currently overloaded", None),
            ("Connection reset before completion", None),
            ("HTTP 429, retry later", None),
            (
                r#"{"error":{"type":"server_error","message":"Service temporarily overloaded","metadata":{"quota_remaining":42}}}"#,
                None,
            ),
        ] {
            assert_eq!(terminal_error_code_from_body(body), expected);
        }
    }

    #[test]
    fn temporary_usage_limits_never_override_explicit_retry_denial() {
        for message in [
            "Usage limit reached. Do not retry this request.",
            "Usage limit reached. Don't retry this request.",
            "Usage limit reached. Don’t retry this request.",
            "Usage limit reached. This request is not retryable.",
            "Usage limit reached. This is a non-retryable error.",
            "Usage limit reached. You cannot retry this request.",
            "Usage limit reached. Cannot retry until the next reset.",
            "Usage limit reached. You can't retry this request.",
            "Usage limit reached. Never retry this request.",
            "Usage limit reached. You must not retry; wait for support.",
        ] {
            let payload = json!({"error": {"type": "usage_limit_reached", "message": message}});
            assert!(!is_retryable_usage_limit_payload(&payload), "{message}");
            assert_eq!(
                terminal_error_code("response.failed", &payload),
                Some("insufficient_quota"),
                "{message}"
            );
            assert_eq!(
                terminal_error_code_from_body(message),
                Some("insufficient_quota"),
                "{message}"
            );
        }
        let payload = json!({"error": {
            "type": "usage_limit_reached",
            "code": "not_retryable",
            "message": "Usage limit reached. Please retry later."
        }});
        assert!(!is_retryable_usage_limit_payload(&payload));
        assert_eq!(
            terminal_error_code("response.failed", &payload),
            Some("insufficient_quota")
        );
    }

    #[test]
    fn exact_uppercase_usage_limit_code_allows_manual_continuation_without_reset_text() {
        let payload = json!({
            "error": {
                "code": "USAGE_LIMIT_EXCEEDED",
                "type": "upstream_error"
            }
        });
        assert!(is_deferred_usage_limit("response.failed", &payload));

        for payload in [
            json!({
                "error": {
                    "code": "USAGE_LIMIT_EXCEEDED",
                    "message": "Permission denied by the provider"
                }
            }),
            json!({
                "error": {
                    "code": "USAGE_LIMIT_EXCEEDED",
                    "retryable": false
                }
            }),
            json!({
                "error": {
                    "code": "USAGE_LIMIT_EXCEEDED",
                    "message": "Quota exhausted"
                }
            }),
        ] {
            assert!(
                !is_deferred_usage_limit("response.failed", &payload),
                "{payload}"
            );
        }
    }

    #[test]
    fn usage_limit_facts_match_the_canonical_predicates() {
        for payload in [
            json!({"error":{"type":"usage_limit_reached","code":"usage_limit_reached","message":"Daily usage limit exceeded."}}),
            json!({"error":{"type":"usage_limit_reached","message":"Usage limit reached. Please retry later."}}),
            json!({"error":{"type":"billing_error","message":"daily usage limit exceeded","retryable":false}}),
            json!({"error":{"type":"server_error","message":"Service temporarily overloaded"}}),
        ] {
            let facts = usage_limit_facts("response.failed", &payload);
            assert_eq!(
                facts.period,
                deferred_usage_limit_period("response.failed", &payload)
            );
            assert_eq!(facts.temporary, is_retryable_usage_limit_payload(&payload));
            assert_eq!(
                facts.deferred_typed,
                is_deferred_usage_limit("response.failed", &payload)
            );
            assert_eq!(facts.retry_decision, explicit_retry_decision(&payload));
        }
    }

    #[test]
    fn usage_limit_facts_reuse_one_payload_context() {
        SUMMARY_SCAN_COUNT.with(|count| count.set(0));
        DETAILS_SCAN_COUNT.with(|count| count.set(0));
        let payload = json!({
            "error": {
                "type": "usage_limit_reached",
                "code": "usage_limit_reached",
                "message": "Usage limit reached. Please retry later."
            }
        });

        let facts = usage_limit_facts("response.failed", &payload);

        let _ = facts;
        assert_eq!(SUMMARY_SCAN_COUNT.with(Cell::get), 1);
        assert_eq!(DETAILS_SCAN_COUNT.with(Cell::get), 1);
    }

    #[test]
    fn terminal_error_policy_shared_contract() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/terminalErrorPolicy.json"
        ))
        .expect("parse shared terminal-error fixtures");
        for case in cases {
            let event = case["event"].as_str().unwrap();
            let payload = json!({ "error": case["error"] });
            assert_eq!(
                terminal_error_code(event, &payload),
                case["expectedCode"].as_str(),
                "{}",
                case["name"],
            );
            if let Some(expected) = case["expectedDeferredUsageLimit"].as_bool() {
                assert_eq!(
                    is_deferred_usage_limit(event, &payload),
                    expected,
                    "{}",
                    case["name"]
                );
                assert!(
                    !is_retryable_usage_limit_payload(&payload),
                    "{}",
                    case["name"]
                );
            }
            if let Some(expected) = case["expectedPeriod"].as_str() {
                assert_eq!(
                    deferred_usage_limit_period(event, &payload).map(|period| period.as_str()),
                    Some(expected),
                    "{}",
                    case["name"]
                );
            }
        }
    }

    #[test]
    fn explicit_retry_decision_preserves_only_canonical_boolean_or_denial_signals() {
        for (payload, expected) in [
            (json!({"error": {"code": "server_error"}}), None),
            (json!({"retryable": "false"}), None),
            (json!({"error": {"retryable": "true"}}), None),
            (json!({"retryable": 0}), None),
            (
                json!({"request": {"retryable": false, "message": "Do not retry"}}),
                None,
            ),
            (
                json!({"error": {"metadata": {"retryable": false, "message": "Do not retry"}}}),
                None,
            ),
            (json!({"retryable": true}), Some(true)),
            (json!({"error": {"retryable": true}}), Some(true)),
            (
                json!({"response": {"error": {"retryable": true}}}),
                Some(true),
            ),
            (json!({"retryable": false}), Some(false)),
            (json!({"error": {"retryable": false}}), Some(false)),
            (
                json!({"response": {"error": {"retryable": false}}}),
                Some(false),
            ),
            (
                json!({"retryable": false, "error": {"retryable": true}}),
                Some(false),
            ),
            (
                json!({"retryable": true, "error": {"retryable": false}}),
                Some(false),
            ),
            (
                json!({"retryable": true, "error": {"retryable": true}, "response": {"error": {"retryable": false}}}),
                Some(false),
            ),
            (
                json!({"retryable": true, "error": {"retryable": false}, "response": {"error": {"retryable": true}}}),
                Some(false),
            ),
            (json!({"error": {"code": "not_retryable"}}), Some(false)),
            (
                json!({"error": {"retryable": true, "message": "Do not retry this request"}}),
                Some(false),
            ),
            (
                json!({"error": {"retryable": true}, "response": {"error": {"message": "Do not retry this request"}}}),
                Some(false),
            ),
        ] {
            assert_eq!(explicit_retry_decision(&payload), expected, "{payload}");
        }
    }

    #[test]
    fn explicit_retry_denials_apply_only_at_known_error_boundaries() {
        for payload in [
            json!({"retryable": false, "code": "server_error"}),
            json!({"error": {"retryable": false, "code": "server_error"}}),
            json!({"response": {"error": {"retryable": false, "code": "server_error"}}}),
            json!({"retryable": true, "error": {"retryable": false, "code": "server_error"}}),
            json!({"retryable": false, "error": {"retryable": true, "code": "server_error"}}),
            json!({"error": "Service temporarily overloaded. Do not retry this request."}),
            json!("Service temporarily overloaded. Do not retry this request."),
        ] {
            assert_eq!(
                terminal_error_code("response.failed", &payload),
                Some("non_retryable_error"),
                "{payload}"
            );
            assert_eq!(
                terminal_error_code_from_body(&payload.to_string()),
                Some("non_retryable_error"),
                "{payload}"
            );
        }
        assert_eq!(
            terminal_error_code_from_body(
                "Service temporarily overloaded. Do not retry this request."
            ),
            Some("non_retryable_error")
        );
        for payload in [
            json!({"error": {"retryable": true, "code": "server_error"}}),
            json!({"error": {"retryable": "false", "code": "server_error"}}),
            json!({"error": {"code": "server_error", "metadata": {"request": {"retryable": false, "prompt": "Do not retry this request"}}}}),
            json!({"error": {"code": "server_error"}, "request": {"retryable": false, "message": "Do not retry this request"}}),
        ] {
            assert_eq!(
                terminal_error_code("response.failed", &payload),
                None,
                "{payload}"
            );
        }
    }

    #[test]
    fn chat_terminal_never_completes_after_dropping_any_tool_call() {
        for (finish_reason, evidence) in [
            (
                "tool_calls",
                ChatTerminalEvidence {
                    has_final_message: false,
                    valid_tool_calls: 1,
                    dropped_tool_calls: 1,
                },
            ),
            (
                "stop",
                ChatTerminalEvidence {
                    has_final_message: true,
                    valid_tool_calls: 0,
                    dropped_tool_calls: 1,
                },
            ),
        ] {
            assert!(matches!(
                classify_chat_terminal(Some(finish_reason), evidence),
                TerminalDisposition::Failed {
                    code: "upstream_tool_call_dropped",
                    ..
                }
            ));
        }
    }

    #[test]
    fn responses_terminal_never_completes_after_dropping_any_tool_call() {
        let terminal = json!({
            "response": {
                "status": "completed"
            }
        });
        let disposition = classify_native_responses_terminal(
            "response.completed",
            &terminal,
            NativeResponsesEvidence {
                has_final_message: true,
                has_compaction_output: false,
                valid_tool_calls: 1,
                dropped_tool_calls: 1,
            },
        );

        assert!(matches!(
            disposition,
            Some(NativeResponsesTerminalDisposition::ProtocolError {
                code: "upstream_tool_call_dropped",
                ..
            })
        ));
    }

    #[test]
    fn responses_terminal_accepts_official_client_action_output_items() {
        let output = vec![
            json!({
                "type": "apply_patch_call",
                "call_id": "patch-1",
                "operation": {"type": "update_file", "path": "src/lib.rs", "diff": "@@"},
                "status": "completed"
            }),
            json!({
                "type": "computer_call",
                "call_id": "computer-1",
                "action": {"type": "click", "x": 10, "y": 20},
                "status": "completed"
            }),
            json!({
                "type": "computer_call",
                "call_id": "computer-2",
                "actions": [{"type": "screenshot"}],
                "status": "completed"
            }),
            json!({
                "type": "mcp_call",
                "id": "mcp-1",
                "name": "read_file",
                "server_label": "files",
                "arguments": "{\"path\":\"src/lib.rs\"}",
                "status": "completed"
            }),
            json!({
                "type": "program",
                "id": "program-1",
                "call_id": "program-call-1",
                "code": "return 1",
                "fingerprint": "sha256:abc"
            }),
            json!({
                "type": "shell_call",
                "call_id": "shell-1",
                "action": {"commands": ["pwd"]},
                "status": "completed"
            }),
            json!({
                "type": "clock_call",
                "id": "clock-1",
                "call_id": "clock-call-1"
            }),
            json!({
                "type": "video_metadata_call",
                "id": "video-1",
                "call_id": "video-call-1",
                "execution": "client"
            }),
            json!({
                "type": "video_read_call",
                "id": "video-2",
                "call_id": "video-call-2",
                "execution": "server"
            }),
            json!({
                "type": "video_read_call",
                "id": "video-3",
                "call_id": "video-call-3",
                "execution": "client"
            }),
        ];
        let response = json!({
            "status": "completed",
            "output": output,
        });
        let mut evidence = NativeResponsesEvidence::default();
        evidence.observe_response_output(&response);

        assert_eq!(evidence.valid_tool_calls, 9);
        assert_eq!(evidence.dropped_tool_calls, 0);
        assert!(matches!(
            classify_completed_native_response(Some("completed"), evidence),
            NativeResponsesTerminalDisposition::Completed
        ));
    }
}
