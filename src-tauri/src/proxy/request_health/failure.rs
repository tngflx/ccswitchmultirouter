use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::proxy) enum FailureSource {
    UpstreamSse,
    UpstreamHttp,
    Transport,
    Proxy,
}

impl FailureSource {
    pub(in crate::proxy) fn parse(source: &str) -> Option<Self> {
        match source {
            "upstream_sse" => Some(Self::UpstreamSse),
            "upstream_http" => Some(Self::UpstreamHttp),
            "transport" => Some(Self::Transport),
            "proxy" => Some(Self::Proxy),
            _ => None,
        }
    }

    pub(in crate::proxy) fn as_str(self) -> &'static str {
        match self {
            Self::UpstreamSse => "upstream_sse",
            Self::UpstreamHttp => "upstream_http",
            Self::Transport => "transport",
            Self::Proxy => "proxy",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::proxy) struct FailureCode(&'static str, &'static str);

// Stable codes only. Values coming from either an upstream or a stored row
// must match one of these entries before crossing the diagnostic boundary.
const FAILURE_CODES: &[FailureCode] = &[
    FailureCode("invalid_prompt", "other"),
    FailureCode("invalid_encrypted_content", "other"),
    FailureCode("context_length_exceeded", "other"),
    FailureCode("rate_limit_exceeded", "rate_limit"),
    FailureCode("rate_limit_error", "rate_limit"),
    FailureCode("usage_limit_reached", "rate_limit"),
    FailureCode("insufficient_quota", "rate_limit"),
    FailureCode("authentication_error", "auth"),
    FailureCode("permission_denied", "auth"),
    FailureCode("invalid_request_error", "other"),
    FailureCode("bio_policy", "other"),
    FailureCode("cyber_policy", "other"),
    FailureCode("misalignment_policy_violation", "other"),
    FailureCode("server_error", "upstream"),
    FailureCode("service_unavailable_error", "upstream"),
    FailureCode("gateway_concurrency_limit", "capacity"),
    FailureCode("gateway_queue_full", "capacity"),
    FailureCode("overloaded_error", "capacity"),
    FailureCode("server_is_overloaded", "capacity"),
    FailureCode("capacity_retry_exhausted", "capacity"),
    FailureCode("capacity_retry_stopped", "capacity"),
    FailureCode("codex_responses_capacity_deadline", "capacity"),
    FailureCode("non_retryable_error", "other"),
    FailureCode("response_pending", "other"),
    FailureCode("cancelled", "other"),
    FailureCode("stream_error", "stream"),
    FailureCode("upstream_sse_frame_too_large", "protocol"),
    FailureCode("upstream_terminal_event_missing", "protocol"),
    FailureCode("upstream_terminal_status_mismatch", "protocol"),
    FailureCode("upstream_final_output_missing", "protocol"),
    FailureCode("upstream_tool_call_dropped", "protocol"),
    FailureCode("upstream_stream_idle_timeout", "timeout"),
    FailureCode("upstream_chunked_eof", "transport"),
    FailureCode("upstream_transport_error", "transport"),
    FailureCode("upstream_body_timeout", "timeout"),
    FailureCode("stream_first_byte_timeout", "timeout"),
    FailureCode("stream_idle_timeout", "timeout"),
    FailureCode("cc_switch_transform_error", "protocol"),
    FailureCode("cc_switch_auth_error", "auth"),
    FailureCode("cc_switch_timeout", "timeout"),
    FailureCode("cc_switch_response_pending", "other"),
    FailureCode("cc_switch_request_health_blocked", "other"),
    FailureCode("cc_switch_no_available_provider", "other"),
    FailureCode("cc_switch_all_providers_circuit_open", "other"),
    FailureCode("cc_switch_admission_queue_timeout", "local_queue"),
    FailureCode("account_protocol_mismatch", "protocol_mismatch"),
    FailureCode("cc_switch_no_providers_configured", "other"),
    FailureCode("cc_switch_max_retries_exceeded", "other"),
    FailureCode("cc_switch_provider_unhealthy", "other"),
    FailureCode("cc_switch_config_error", "other"),
    FailureCode("cc_switch_invalid_request", "other"),
    FailureCode("cc_switch_database_error", "other"),
    FailureCode("cc_switch_internal_error", "other"),
    FailureCode("cc_switch_proxy_error", "other"),
];

impl FailureCode {
    pub(in crate::proxy) fn parse(code: &str) -> Option<Self> {
        FAILURE_CODES.iter().find(|known| known.0 == code).copied()
    }

    pub(in crate::proxy) fn as_str(self) -> &'static str {
        self.0
    }

    pub(super) fn category(self) -> &'static str {
        self.1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::proxy) struct FailureCause {
    pub source: FailureSource,
    pub code: Option<FailureCode>,
}

impl FailureCause {
    pub(in crate::proxy) fn new(source: FailureSource, code: &str) -> Self {
        Self {
            source,
            code: FailureCode::parse(code),
        }
    }

    pub(in crate::proxy) fn upstream_response(
        source: FailureSource,
        kind: &str,
        event: &Value,
    ) -> Self {
        let error = event
            .pointer("/response/error")
            .or_else(|| event.get("error"))
            .unwrap_or(event);
        let exact = ["code", "type"].into_iter().find_map(|key| {
            error
                .get(key)
                .and_then(Value::as_str)
                .and_then(FailureCode::parse)
        });
        let policy_code = || {
            super::super::providers::codex_terminal::terminal_error_code(kind, event)
                .and_then(FailureCode::parse)
        };
        let policy = policy_code();
        let code = match exact {
            Some(_code) if policy.is_some_and(|value| value.category() == "protocol_mismatch") => {
                policy
            }
            Some(code) if code.category() == "capacity" => policy.or(Some(code)),
            Some(code) => Some(code),
            None => policy,
        };
        Self { source, code }
    }

    pub(in crate::proxy) fn transport_chain(chain: &str) -> Self {
        let chain = chain.to_ascii_lowercase();
        let code = if chain.contains("unexpected eof during chunk size line")
            || chain.contains("unexpected eof during chunked encoding")
            || chain.contains("chunked encoding, expected more data")
        {
            "upstream_chunked_eof"
        } else if chain.contains("timed out") || chain.contains("timeout") {
            "upstream_body_timeout"
        } else {
            "upstream_transport_error"
        };
        Self::new(FailureSource::Transport, code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_distinguishes_chunked_eof_signatures_from_generic_disconnects() {
        for chain in [
            "unexpected EOF during chunk size line",
            "unexpected EOF during chunked encoding",
            "chunked encoding, expected more data",
        ] {
            assert_eq!(
                FailureCause::transport_chain(chain),
                FailureCause::new(FailureSource::Transport, "upstream_chunked_eof"),
            );
        }
        assert_eq!(
            FailureCause::transport_chain("error decoding response body"),
            FailureCause::new(FailureSource::Transport, "upstream_transport_error"),
        );
    }

    #[test]
    fn account_protocol_mismatch_is_terminal_even_with_generic_upstream_codes() {
        for source in [FailureSource::UpstreamHttp, FailureSource::UpstreamSse] {
            let error = serde_json::json!({
                "type":"server_error",
                "message":"Model requires Responses for tool calls; this account only supports Chat Completions",
                "retryable":true,
            });
            let event = if source == FailureSource::UpstreamHttp {
                serde_json::json!({"error":error})
            } else {
                serde_json::json!({"response":{"error":error}})
            };
            let code = FailureCause::upstream_response(source, "response.failed", &event)
                .code
                .unwrap();
            assert_eq!(code.as_str(), "account_protocol_mismatch");
            assert_eq!(code.category(), "protocol_mismatch");
        }
    }

    #[test]
    fn permanent_classification_takes_precedence_over_capacity_code() {
        let payload = serde_json::json!({"response":{"error":{
            "code":"gateway_concurrency_limit",
            "type":"authentication_error",
        }}});
        assert_eq!(
            FailureCause::upstream_response(
                FailureSource::UpstreamSse,
                "response.failed",
                &payload
            ),
            FailureCause::new(FailureSource::UpstreamSse, "authentication_error"),
        );
    }
}

#[derive(Clone, Debug)]
pub(in crate::proxy) struct FailureDiagnostic {
    pub cause: FailureCause,
    pub upstream_status: Option<u16>,
    pub trace_id: Option<uuid::Uuid>,
}

impl FailureDiagnostic {
    pub(in crate::proxy) fn new(
        cause: FailureCause,
        upstream_status: Option<u16>,
        trace: &str,
    ) -> Self {
        Self {
            cause,
            upstream_status: upstream_status.filter(|status| (100..=599).contains(status)),
            trace_id: uuid::Uuid::try_parse(trace).ok(),
        }
    }
}
