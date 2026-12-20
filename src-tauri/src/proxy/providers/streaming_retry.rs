//! Responses SSE 流中断的有界自动重连
//!
//! forwarder 的语义预热（`validate_responses_stream_start`）只保护提交前的失败：
//! 一旦上游发出第一个 productive 事件，响应就提交给下游客户端，此后上游掐断
//! SSE（Cloudflare 空闲切断、连接池陈旧连接等）会直接以 `stream_error` 终止整轮
//! 请求。官方 Codex CLI 对同类中断用 `stream_max_retries`（默认 5 次）整请求重发
//! 吸收；本模块把同样的语义移植到代理侧。
//!
//! 代理与 CLI 的关键差异：CLI 重试时可以丢弃已渲染的部分输出重画 UI，代理无法
//! 撤回已发给客户端的字节。因此重试只在下游尚未收到任何实质内容（至多收到
//! `message_start`/`ping` 这类协议脚手架）时进行——这恰好覆盖最常见的中断窗口：
//! 预热在 reasoning `output_item.added`（不向下游产出字节）后提交，随后模型长时间
//! 静默思考，空闲切断发生时下游只收到过 `message_start`。重试用全新的转换器实例
//! 重发同一上游请求，并抑制重复的 `message_start`，对客户端完全透明；一旦转发过
//! 实质内容，行为与现状一致（错误事件透传）。
//!
//! 上游明确失败由共享 terminal policy 分类：配额、鉴权、权限等永久错误不重试，
//! 临时过载只在尚未交付实质输出时重连。传输失败的可重试标记由转换器附加的
//! [`RETRYABLE_STREAM_MARKER`] 注释行提供，不能仅凭上游透传的 `error.type`
//! 绕过永久错误或已交付输出的边界。
//!
//! 包装器同时承担正常流转期间的思考期心跳：推理模型隐藏思考时上游可整段
//! 无事件，`message_start` 之后上游每静默 [`KEEPALIVE_INTERVAL`] 即向下游发
//! 一次 ping（至多 [`UPSTREAM_SILENCE_KEEPALIVE_LIMIT`]），防止下游空闲计时
//! 器（本代理 120s passthrough 超时、Claude Code 字节级 stream watchdog）把
//! 长思考误判为断流。

use super::codex_terminal::{
    classify_native_responses_terminal, preserve_responses_terminal_error,
    terminal_continuation_exclusion, terminal_error_code, terminal_error_payload,
    NativeResponsesEvidence, NativeResponsesTerminalDisposition, TerminalContinuationExclusion,
};
use super::streaming_responses::{
    anthropic_error_sse, anthropic_sse,
    create_anthropic_sse_stream_from_responses_with_web_search_options, RETRYABLE_STREAM_MARKER,
};
use crate::proxy::error::{is_dns_resolution_detail, ProxyError};
use crate::proxy::forwarder::{
    parse_retry_after_delay, CodexAdmissionRetryHandle, CODEX_RATE_LIMIT_MAX_SINGLE_DELAY,
    CODEX_RATE_LIMIT_TOTAL_DELAY_BUDGET,
};
use crate::proxy::hyper_client::ProxyResponse;
use crate::proxy::request_health::failure::{FailureCause, FailureSource};
use crate::proxy::request_health::retries::{self, RetryEvent};
use crate::proxy::sse::{
    strip_sse_field, BoundedSseFrames, SseBlocks, SseFrame, SsePrefix, SsePrefixMatch,
};
use bytes::{Bytes, BytesMut};
use futures::stream::{Stream, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// 与官方 Codex CLI 的 `stream_max_retries` 默认值对齐。
///
/// 普通流中断和容量类失败共用这一条硬上限；它们只在等待策略和
/// 错误分类上不同，任何路径都不能把单个请求扩展到五次以上重试。
pub(crate) const STREAM_MAX_RETRIES: u32 = 5;
pub(crate) const UNLIMITED_RETRY_MIN_DELAY: Duration = Duration::from_millis(200);

/// 明确要求稍后再试的容量/并发失败，在没有 `Retry-After` 时先等待五分钟。
/// 后续尝试按 2^n 增长（5、10、20、40、80 分钟），避免在持续过载时
/// 以几百毫秒的快速重放把同一个拥塞窗口打得更糟。
pub(crate) const CAPACITY_RETRY_LONG_DELAY: Duration = Duration::from_secs(5 * 60);

/// 长等待仍然受容量重试次数约束：最多五次，退避总和为 155 分钟。
pub(crate) const CAPACITY_RETRY_LONG_TOTAL_DELAY_BUDGET: Duration =
    Duration::from_secs(5 * 60 * ((1u64 << STREAM_MAX_RETRIES) - 1));

/// Capacity retry delay for a one-based retry attempt.
pub(crate) fn capacity_retry_delay(attempt: u32) -> Duration {
    capacity_retry_delay_with_cap(attempt, Duration::ZERO)
}

/// Same backoff, optionally capped for interactive sessions.
///
/// A zero cap preserves the historical 5/10/20/40/80-minute sequence; a
/// positive cap bounds every single wait while keeping the retry count intact.
pub(crate) fn capacity_retry_delay_with_cap(attempt: u32, cap: Duration) -> Duration {
    let shift = attempt.saturating_sub(1).min(STREAM_MAX_RETRIES - 1);
    let delay = CAPACITY_RETRY_LONG_DELAY
        .checked_mul(1u32 << shift)
        .unwrap_or(CAPACITY_RETRY_LONG_TOTAL_DELAY_BUDGET);
    if cap.is_zero() {
        delay
    } else {
        delay.min(cap)
    }
}

/// 重连等待与正常流转静默期间向下游发 keepalive 的间隔。
///
/// 退避（≤3.2s）+ 重连（≤60s）+ 等待重连后首个事件（≤60s）三段串联可超过
/// 下游 `create_logged_passthrough_stream` 的单次 120s 空闲超时；每段内部
/// 都合规也可能被外层掐掉。周期性 ping 喂空闲计时器，保住合法的重试窗口。
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const STREAM_KEEPALIVE_COMMENT: &[u8] = b": ping\n\n";

/// 正常流转期间容忍的上游连续静默上限，超过后停止心跳。
///
/// 推理模型（GPT-5 系）隐藏思考期间可能长时间不产出任何 SSE 事件——未请求
/// reasoning summary 时全程零事件，请求了摘要其增量也可能明显滞后。这种
/// 静默是合法的"仍在生成"状态，但下游无从分辨：本代理的 120s passthrough
/// 空闲超时会先掐断，即便调大，Claude Code 自身的字节级 stream watchdog
/// （2.1.157 实测 180s，当前版本默认 5 分钟）也会中止请求。心跳在此窗口内
/// 持续喂两级计时器。恢复流在宽限期和配置的空闲超时用完后自行终止，
/// 以便重试层处理超时。未启用重连的流仍由下游空闲超时处理。
pub(crate) const UPSTREAM_SILENCE_KEEPALIVE_LIMIT: Duration = Duration::from_secs(300);

pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

enum UpstreamRead {
    Item(Option<Result<Bytes, std::io::Error>>),
    Keepalive,
}

struct UpstreamSseIdle {
    last_read: tokio::time::Instant,
    last_keepalive: tokio::time::Instant,
    keepalive_interval: Duration,
    idle_timeout: Duration,
}

impl UpstreamSseIdle {
    fn new(reconnector: Option<&StreamReconnector>) -> Self {
        let now = tokio::time::Instant::now();
        Self {
            last_read: now,
            last_keepalive: now,
            keepalive_interval: reconnector
                .map_or(KEEPALIVE_INTERVAL, StreamReconnector::keepalive_interval),
            idle_timeout: reconnector.map_or(Duration::ZERO, |reconnector| {
                reconnector.upstream_idle_timeout
            }),
        }
    }

    async fn read(&mut self, stream: &mut ByteStream, established: bool) -> UpstreamRead {
        let grace_deadline = self.last_read + UPSTREAM_SILENCE_KEEPALIVE_LIMIT;
        let keepalive_at = self.last_read.max(self.last_keepalive) + self.keepalive_interval;
        let item = if !established || (self.idle_timeout.is_zero() && keepalive_at > grace_deadline)
        {
            stream.next().await
        } else {
            // Keep the outer logger alive until this deadline reaches the replay guard.
            let idle_deadline = grace_deadline + self.idle_timeout;
            let wake_at = keepalive_at.min(idle_deadline);
            match tokio::time::timeout_at(wake_at, stream.next()).await {
                Ok(item) => item,
                Err(_) if !self.idle_timeout.is_zero() && wake_at == idle_deadline => Some(Err(
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream SSE idle timeout"),
                )),
                Err(_) => {
                    self.last_keepalive = tokio::time::Instant::now();
                    return UpstreamRead::Keepalive;
                }
            }
        };
        if matches!(item.as_ref(), Some(Ok(bytes)) if !bytes.is_empty()) {
            self.last_read = tokio::time::Instant::now();
        }
        UpstreamRead::Item(item)
    }
}

type ConnectFuture = Pin<Box<dyn Future<Output = Result<ProxyResponse, ConnectError>> + Send>>;
#[cfg(test)]
type TestConnectFuture = Pin<Box<dyn Future<Output = Result<ProxyResponse, ProxyError>> + Send>>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConnectError {
    #[error(transparent)]
    Proxy(#[from] ProxyError),
    #[error("capacity replay did not reach transport within the Codex Responses event window")]
    CapacityDispatchDeadline,
}

pub(crate) type ConnectFn = Box<dyn Fn(StreamRetryAttempt) -> ConnectFuture + Send + Sync>;

#[derive(Clone, Copy)]
struct ReconnectTerminal {
    code: &'static str,
    message: &'static str,
}

impl ReconnectTerminal {
    fn new(code: &'static str) -> Self {
        let message = match code {
            "authentication_error" => "Upstream authentication failed during reconnect; refresh the provider credentials before retrying.",
            "permission_denied" => "The upstream provider denied this request; review the provider permissions before retrying.",
            "insufficient_quota" => "The upstream provider has no usable quota; review the provider billing or usage limits before retrying.",
            "context_length_exceeded" => "The upstream request exceeds the context limit; reduce its context before retrying.",
            "response_pending" => TerminalContinuationExclusion::Pending.message(),
            "overloaded_error" => "The upstream provider is overloaded; automatic capacity retry is disabled.",
            "gateway_concurrency_limit" => "The upstream account concurrency limit was reached; the route budget is cooling down before another attempt.",
            "gateway_queue_full" => "The upstream gateway queue is full; the route budget is cooling down before another attempt.",
            "capacity_retry_stopped" => "Upstream capacity recovery stopped because the reconnect did not produce another confirmed capacity response",
            "upstream_sse_frame_too_large" => "An upstream SSE event exceeded the proxy's size limit; automatic replay stopped because the event could not be classified.",
            _ => "The upstream request or reconnect configuration was rejected; review it before retrying.",
        };
        Self { code, message }
    }

    fn capacity_wait_exceeded() -> Self {
        Self {
            code: "overloaded_error",
            message: "The upstream provider is overloaded and its retry could not fit the permitted wait.",
        }
    }

    fn error(self) -> Value {
        let mut error = json!({"type":self.code,"code":self.code,"message":self.message});
        // Disabling safe same-request capacity replay does not disable the
        // separately configured Aggressive Desktop continuation. Only actual
        // permanent failures or an unknown reconnect outcome prohibit both.
        if self.code != "overloaded_error" {
            error["retryable"] = json!(false);
        }
        error
    }

    fn from_exclusion(exclusion: TerminalContinuationExclusion) -> Self {
        Self {
            code: exclusion.code(),
            message: exclusion.message(),
        }
    }

    #[cfg(test)]
    fn native(self, response_id: Option<&str>) -> Bytes {
        self.native_frame(response_id).bytes
    }

    fn native_frame(self, response_id: Option<&str>) -> NativeResponsesFrame {
        let payload = json!({"type":"error","error":self.error()});
        normalize_native_responses_failure(
            NativeResponsesFrame::new(Bytes::new(), Some(payload), true),
            Some("error"),
            response_id,
        )
        .with_failure(FailureCause::new(FailureSource::Proxy, self.code))
    }

    fn chat(self) -> Bytes {
        let payload = json!({"error":self.error()});
        Bytes::from(format!("data: {payload}\n\ndata: [DONE]\n\n"))
    }

    fn anthropic(self) -> Bytes {
        anthropic_sse("error", &json!({"type":"error","error":self.error()}))
    }
}

struct ReconnectFailure {
    reason: String,
    reason_class: &'static str,
    terminal: Option<ReconnectTerminal>,
    upstream_status: Option<u16>,
    retry_after: Option<Duration>,
    long_wait_capacity: bool,
    /// Positive evidence that a retrying-capacity reconnect response is itself
    /// another capacity response. Transport failures and unreadable bodies are
    /// deliberately false so a capacity replay cannot turn into an unbounded
    /// transport retry loop.
    capacity_retryable: bool,
}

enum ReconnectProgress {
    Heartbeat,
    Finished(Result<(ByteStream, u16), ReconnectFailure>),
}

#[derive(Clone, Copy)]
enum ReconnectStage {
    NativeResponses,
    CodexAnthropic,
    ChatCompletions,
    CodexChatCompletions,
    ClaudeResponses,
}

impl ReconnectStage {
    fn diagnostic_name(self) -> &'static str {
        match self {
            Self::NativeResponses => "native_responses",
            Self::ChatCompletions | Self::CodexChatCompletions => "chat_completions",
            Self::CodexAnthropic | Self::ClaudeResponses => "anthropic_messages",
        }
    }

    fn verifies_codex_sse(self) -> bool {
        matches!(
            self,
            Self::NativeResponses | Self::CodexAnthropic | Self::CodexChatCompletions
        )
    }
}

const RECONNECT_ERROR_BODY_LIMIT: usize = 16 * 1024;

fn permanent_reconnect_status(status: http::StatusCode) -> Option<ReconnectTerminal> {
    let code = match status.as_u16() {
        401 => "authentication_error",
        402 => "insufficient_quota",
        403 => "permission_denied",
        // The local proxy uses 424 when a sent request's outcome is unknown.
        424 => "response_pending",
        400..=499 if !super::codex_terminal::http_error_status_is_retryable(status.as_u16()) => {
            "invalid_request_error"
        }
        _ => return None,
    };
    Some(ReconnectTerminal::new(code))
}

fn permanent_reconnect_payload(payload: &Value) -> Option<ReconnectTerminal> {
    terminal_continuation_exclusion("response.failed", payload)
        .map(ReconnectTerminal::from_exclusion)
        .or_else(|| {
            let code = terminal_error_code("response.failed", payload)?;
            if is_gateway_capacity_code(code) {
                return super::codex_terminal::explicit_retry_decision(payload)
                    .filter(|decision| !decision)
                    .map(|_| ReconnectTerminal::new("invalid_request_error"));
            }
            Some(permanent_reconnect_terminal(code))
        })
}

fn is_gateway_capacity_code(code: &str) -> bool {
    matches!(code, "gateway_concurrency_limit" | "gateway_queue_full")
}

fn permanent_reconnect_terminal(code: &'static str) -> ReconnectTerminal {
    let code = match code {
        "account_protocol_mismatch" => "account_protocol_mismatch",
        "cc_switch_admission_queue_timeout" => "cc_switch_admission_queue_timeout",
        "response_pending" => "response_pending",
        "authentication_error" => "authentication_error",
        "insufficient_quota" => "insufficient_quota",
        "permission_denied" => "permission_denied",
        "context_length_exceeded" => "context_length_exceeded",
        // Other permanent request categories use the adapter's generic code.
        _ => "invalid_request_error",
    };
    ReconnectTerminal::new(code)
}

impl ReconnectFailure {
    fn is_gateway_capacity_pressure(&self) -> bool {
        self.terminal.is_some_and(|terminal| {
            matches!(
                terminal.code,
                "gateway_concurrency_limit" | "gateway_queue_full"
            )
        })
    }

    fn confirms_capacity(&self) -> bool {
        self.capacity_retryable
            && matches!(
                self.reason_class,
                "reconnect_http_failure" | "reconnect_transport_failure"
            )
    }

    fn capacity_dispatch_deadline() -> Self {
        Self {
            reason: "capacity retry does not fit the Codex Responses event window".to_string(),
            reason_class: CODEX_RESPONSES_CAPACITY_DEADLINE,
            terminal: None,
            upstream_status: None,
            retry_after: None,
            long_wait_capacity: false,
            capacity_retryable: false,
        }
    }

    fn unverified_codex_replay(terminal: Option<ReconnectTerminal>) -> Self {
        Self {
            reason: "Codex reconnect returned no verified protocol outcome".to_string(),
            reason_class: "reconnect_unverified_response",
            terminal: Some(terminal.unwrap_or_else(|| ReconnectTerminal::new("response_pending"))),
            upstream_status: None,
            retry_after: None,
            long_wait_capacity: false,
            capacity_retryable: false,
        }
    }

    fn from_error(error: &ProxyError, capacity_enabled: bool) -> Self {
        let mut temporary_usage_limit = false;
        let terminal = match error {
            ProxyError::AuthError(_) => Some(ReconnectTerminal::new("authentication_error")),
            ProxyError::AdmissionQueueTimeout { .. } => Some(ReconnectTerminal {
                code: "cc_switch_admission_queue_timeout",
                message: "CC Switch's local provider queue timed out before reconnecting. No upstream retry was sent.",
            }),
            ProxyError::ResponsePending(_) => Some(ReconnectTerminal::new("response_pending")),
            ProxyError::InvalidRequest(_)
            | ProxyError::ConfigError(_)
            | ProxyError::RequestHealthBlocked(_) => {
                Some(ReconnectTerminal::new("invalid_request_error"))
            }
            ProxyError::UpstreamError { status, body } => {
                let payload = body.as_deref().map(terminal_error_payload);
                let exclusion = payload.as_ref().and_then(|payload| {
                    terminal_continuation_exclusion("response.failed", payload)
                });
                if let Some(exclusion) = exclusion {
                    Some(ReconnectTerminal::from_exclusion(exclusion))
                } else if *status == 424 {
                    Some(ReconnectTerminal::new("response_pending"))
                } else if let Some(code) = payload
                    .as_ref()
                    .and_then(gateway_capacity_pressure_payload_code)
                {
                    Some(ReconnectTerminal::new(code))
                } else {
                    temporary_usage_limit =
                        super::codex_terminal::http_error_status_is_retryable(*status)
                            && payload
                                .as_ref()
                                .is_some_and(is_retryable_usage_limit_payload);
                    if temporary_usage_limit && !capacity_enabled {
                        Some(ReconnectTerminal::new("overloaded_error"))
                    } else {
                        payload
                            .as_ref()
                            .and_then(|payload| terminal_error_code("response.failed", payload))
                            .map(permanent_reconnect_terminal)
                            .or_else(|| {
                                http::StatusCode::from_u16(*status)
                                    .ok()
                                    .and_then(permanent_reconnect_status)
                            })
                    }
                }
            }
            _ => None,
        };
        Self {
            reason: "reconnect transport or preflight failed".to_string(),
            reason_class: "reconnect_transport_failure",
            terminal,
            upstream_status: match error {
                ProxyError::UpstreamError { status, .. } => Some(*status),
                _ => None,
            },
            retry_after: None,
            long_wait_capacity: capacity_enabled && temporary_usage_limit,
            capacity_retryable: capacity_enabled && temporary_usage_limit,
        }
    }

    async fn from_response(response: ProxyResponse, capacity_enabled: bool) -> Self {
        let status = response.status();
        let retry_after = parse_retry_after_delay(response.headers());
        let mut failure = Self {
            reason: format!("reconnect got HTTP {} from upstream", status.as_u16()),
            reason_class: "reconnect_http_failure",
            terminal: permanent_reconnect_status(status),
            upstream_status: Some(status.as_u16()),
            retry_after,
            long_wait_capacity: false,
            capacity_retryable: false,
        };
        // Even a permanent HTTP status can carry a more specific exclusion.
        // Inspect it once under the same time/decoded-byte cap as capacity errors.
        let encoding = crate::proxy::content_encoding::get_content_encoding(response.headers());
        let body = match tokio::time::timeout(
            Duration::from_secs(5),
            response.bytes_with_limit(RECONNECT_ERROR_BODY_LIMIT),
        )
        .await
        {
            Ok(Ok(bytes)) => match encoding {
                Some(encoding) => crate::proxy::content_encoding::decompress_body_with_limit(
                    &encoding,
                    &bytes,
                    RECONNECT_ERROR_BODY_LIMIT,
                )
                .ok()
                .flatten(),
                None => Some(bytes.to_vec()),
            },
            _ => None,
        };
        let payload = body
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|body| !body.trim().is_empty())
            .map(terminal_error_payload);
        let Some(payload) = payload.as_ref() else {
            return failure;
        };
        if let Some(exclusion) = terminal_continuation_exclusion("response.failed", payload) {
            failure.terminal = Some(ReconnectTerminal::from_exclusion(exclusion));
            return failure;
        }
        if failure.terminal.is_some() {
            return failure;
        }
        failure.terminal = terminal_error_code("response.failed", payload)
            .filter(|code| !is_gateway_capacity_code(code))
            .map(permanent_reconnect_terminal);
        if failure.terminal.is_none() {
            if let Some(code) = gateway_capacity_pressure_payload_code(payload) {
                failure.terminal = Some(ReconnectTerminal::new(code));
            }
        }
        if failure.terminal.is_none() && is_capacity_error_payload(payload, Some(status)) {
            if error_conflicts_with_lifecycle(payload) {
                failure.terminal = Some(ReconnectTerminal::new("response_pending"));
            } else if capacity_enabled {
                failure.capacity_retryable = true;
                failure.long_wait_capacity = capacity_error_requires_long_wait(payload);
            } else if payload.is_object() || is_retryable_usage_limit_payload(payload) {
                // Preserve the existing silent fallback for untyped plaintext
                // overloads when capacity retry is disabled.
                failure.terminal = Some(ReconnectTerminal::new("overloaded_error"));
            }
        }
        failure
    }
}

// Codex's default parsed-SSE idle timeout is 300s; comments do not reset it.
// Leave a minute for the upstream reconnect and delivery of actual SSE data.
const CODEX_RESPONSES_CAPACITY_DISPATCH_WINDOW: Duration = Duration::from_secs(240);
const CODEX_RESPONSES_FIRST_CAPACITY_MIN_DELAY: Duration = Duration::from_secs(210);
// Leave room for timer wakeup and polling before the absolute dispatch cutoff.
const CODEX_RESPONSES_CAPACITY_WAKE_MARGIN: Duration = Duration::from_secs(1);
const CODEX_RESPONSES_CAPACITY_DEADLINE: &str = "codex_responses_capacity_deadline";

#[derive(Clone, Default)]
pub(crate) struct CodexResponsesRetryWindow(
    std::sync::Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
);

impl CodexResponsesRetryWindow {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn start(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(tokio::time::Instant::now);
    }

    pub(crate) fn note_event(&self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) =
            Some(tokio::time::Instant::now());
    }

    fn dispatch_deadline(&self) -> tokio::time::Instant {
        *self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(tokio::time::Instant::now)
            + CODEX_RESPONSES_CAPACITY_DISPATCH_WINDOW
    }
}

/// Observe only generated Responses frames: callers never pass raw provider bytes.
pub(crate) fn observe_codex_responses_retry_events<E: Send>(
    stream: impl Stream<Item = Result<Bytes, E>> + Send,
    window: Option<CodexResponsesRetryWindow>,
) -> impl Stream<Item = Result<Bytes, E>> + Send {
    // Keep the adapter in one place rather than moving its entire nested
    // stream state out of `once` and into `flatten` on the worker stack.
    let mut stream = Box::pin(stream);
    async_stream::stream! {
        if let Some(window) = &window {
            window.start();
        }
        while let Some(item) = stream.next().await {
            if let Some(window) = &window {
                if item
                    .as_ref()
                    .is_ok_and(|bytes| bytes.starts_with(b"event: "))
                {
                    window.note_event();
                }
            }
            yield item;
        }
    }
}

#[derive(Default)]
struct ReconnectWaitState {
    retry_after: Option<Duration>,
    long_wait_capacity: bool,
    total_delay: Duration,
}

impl ReconnectWaitState {
    fn record(&mut self, failure: &ReconnectFailure) {
        self.retry_after = failure.retry_after;
        self.long_wait_capacity |= failure.long_wait_capacity;
    }

    fn budget(&self, long_wait: bool) -> Duration {
        if long_wait || self.long_wait_capacity {
            CAPACITY_RETRY_LONG_TOTAL_DELAY_BUDGET
        } else {
            CODEX_RATE_LIMIT_TOTAL_DELAY_BUDGET
        }
    }

    fn exhausted(&self, long_wait: bool) -> bool {
        self.total_delay >= self.budget(long_wait)
    }

    fn plan_delay(
        &self,
        attempt: u32,
        long_wait: bool,
        unlimited: bool,
        dispatch_deadline: Option<tokio::time::Instant>,
        capacity_wait_cap: Option<Duration>,
    ) -> Option<Duration> {
        let is_capacity_retry = capacity_wait_cap.is_some();
        let capacity_cap = capacity_wait_cap.unwrap_or_default();
        // Prior capacity waits still count toward the request's total budget.
        // A verified replay can then fail as a separate transport interruption.
        let budget_long_wait = self.long_wait_capacity || long_wait;
        let current_long_wait = is_capacity_retry && budget_long_wait;
        let fallback = if current_long_wait {
            capacity_retry_delay_with_cap(attempt, capacity_cap)
        } else {
            backoff_delay(attempt)
        };
        let single_cap = if current_long_wait {
            fallback
        } else if !capacity_cap.is_zero() {
            CODEX_RATE_LIMIT_MAX_SINGLE_DELAY.min(capacity_cap)
        } else {
            CODEX_RATE_LIMIT_MAX_SINGLE_DELAY
        };
        let remaining = dispatch_deadline.map(|deadline| {
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .saturating_sub(CODEX_RESPONSES_CAPACITY_WAKE_MARGIN)
        });
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return None;
        }
        let requested = if let Some(delay) = self.retry_after {
            // The advertised wait is a floor for confirmed capacity rejections.
            if is_capacity_retry
                && (delay > single_cap || remaining.is_some_and(|window| delay > window))
            {
                return None;
            }
            delay.min(single_cap)
        } else if let Some(remaining) = remaining.filter(|_| current_long_wait && attempt == 1) {
            let delay = fallback.min(remaining);
            // A configured cap can opt in to a wait shorter than the default minimum.
            if delay < CODEX_RESPONSES_FIRST_CAPACITY_MIN_DELAY && capacity_cap.is_zero() {
                return None;
            }
            delay
        } else {
            fallback.min(single_cap)
        };
        let delay = if unlimited {
            // A gateway returning Retry-After: 0 must not create a busy loop.
            requested.max(UNLIMITED_RETRY_MIN_DELAY)
        } else {
            requested.min(
                self.budget(budget_long_wait)
                    .saturating_sub(self.total_delay),
            )
        };
        if remaining.is_some_and(|remaining| delay > remaining || delay < requested)
            || (is_capacity_retry && self.retry_after.is_some() && delay < requested)
        {
            return None;
        }
        Some(delay)
    }

    fn commit_delay(&mut self, long_wait: bool, delay: Duration) {
        self.long_wait_capacity |= long_wait;
        self.retry_after = None;
        self.total_delay = self.total_delay.saturating_add(delay);
    }
}

/// 重新向同一供应商发起原始上游请求的工厂。
///
/// 由 `Forwarder::forward` 在发出首次请求前捕获最终解析的 URL/headers/body 构造；
/// 每次调用发出一条全新的上游连接；工厂在发送前重新验证当前重试策略与
/// 捕获的供应商/账号身份，并刷新该账号的托管认证，覆盖容量重试的长等待。
pub struct StreamReconnector {
    connect: ConnectFn,
    admission: Option<Arc<CodexAdmissionRetryHandle>>,
    first_byte_timeout: Duration,
    upstream_idle_timeout: Duration,
    max_retries: u32,
    capacity_retry_enabled: bool,
    /// Per-wait cap for capacity backoff. Zero keeps the historical sequence.
    capacity_retry_max_wait: Duration,
    unlimited_reconnects: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    codex_responses_retry_window: Option<CodexResponsesRetryWindow>,
    /// Codex's Chat bridge can receive a JSON error envelope after the retry
    /// heartbeat even when the upstream declares `text/event-stream`. Generic
    /// Chat callers retain the historical pass-through behavior.
    codex_chat_bridge: bool,
}

/// 上游原生 Responses SSE 的最小排障关联信息。
///
/// 这里只保留本地 session/provider/model 标识，不携带请求正文、header 或完整
/// 上游错误消息；错误消息只会以固定类别和短 hash 进入 router log。
#[derive(Clone)]
pub(crate) struct StreamLogContext {
    pub(crate) request_trace: String,
    pub(crate) session_id: String,
    pub(crate) model: String,
    pub(crate) provider_id: String,
    pub(crate) admission: Option<Arc<CodexAdmissionRetryHandle>>,
}

fn admission_for_stream(
    reconnector: Option<&StreamReconnector>,
    context: Option<&StreamLogContext>,
) -> Option<Arc<CodexAdmissionRetryHandle>> {
    reconnector
        .and_then(StreamReconnector::codex_admission)
        .cloned()
        .or_else(|| context.and_then(|context| context.admission.clone()))
}

#[cfg(test)]
type CapturedStreamDiagnostic = (String, std::collections::HashMap<String, String>);

#[cfg(test)]
thread_local! {
    static TEST_STREAM_DIAGNOSTICS: std::cell::RefCell<Vec<CapturedStreamDiagnostic>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn append_stream_diagnostic(event: &str, fields: &[(&str, String)]) {
    #[cfg(test)]
    TEST_STREAM_DIAGNOSTICS.with(|events| {
        events.borrow_mut().push((
            event.to_string(),
            fields
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        ));
    });
    #[cfg(not(test))]
    crate::proxy::codex_router_log::append_event(event, fields);
}

/// Correlates a scheduled retry with its eventual transport invocation. The
/// reconnect factory can fail policy/auth checks without dispatching a request.
pub(crate) struct StreamRetryAttempt {
    trace_and_provider: Option<(String, String)>,
    stage: &'static str,
    attempt: u32,
    dispatch_deadline: Option<tokio::time::Instant>,
}

impl StreamRetryAttempt {
    pub(crate) fn begin_dispatch(self, transport: &'static str) -> Result<(), ConnectError> {
        if self
            .dispatch_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            return Err(ConnectError::CapacityDispatchDeadline);
        }
        retries::record(RetryEvent::StreamDispatched);
        if let Some((trace, provider)) = self.trace_and_provider {
            log_stream_retry_attempt(
                trace,
                &provider,
                "stream_retry_dispatch",
                self.stage,
                self.attempt,
                ("transport", transport),
            );
        }
        Ok(())
    }
}

fn log_stream_retry_attempt(
    trace: String,
    provider: &str,
    event: &str,
    stage: &str,
    attempt: u32,
    detail: (&str, &str),
) {
    append_stream_diagnostic(
        event,
        &[
            ("trace", trace),
            ("provider", sanitize_diagnostic_token(provider)),
            ("stage", stage.to_string()),
            ("attempt", attempt.to_string()),
            (detail.0, detail.1.to_string()),
        ],
    );
}

#[derive(Clone, Copy)]
enum NativeStreamOutcome {
    Completed,
    Incomplete,
    UpstreamFailed,
    ProtocolError,
    RetryExhausted,
    Cancelled,
    Unknown,
}

impl NativeStreamOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::UpstreamFailed => "upstream_failed",
            Self::ProtocolError => "protocol_error",
            Self::RetryExhausted => "retry_exhausted",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

// This records the proxy's selected terminal or cancellation. It cannot
// acknowledge client delivery. Create it before polling so an unpolled stream
// has an explicit unknown outcome when dropped.
struct NativeStreamOutcomeGuard {
    request_trace: Option<String>,
    started: bool,
    attempt: u32,
    finished: bool,
}

impl NativeStreamOutcomeGuard {
    fn new(context: Option<&StreamLogContext>) -> Self {
        Self {
            request_trace: context.map(|context| context.request_trace.clone()),
            started: false,
            attempt: 0,
            finished: false,
        }
    }

    fn finish(&mut self, outcome: NativeStreamOutcome) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(trace) = self.request_trace.as_ref() {
            append_stream_diagnostic(
                "stream_outcome",
                &[
                    ("trace", trace.clone()),
                    ("stage", "native_responses".to_string()),
                    ("attempt", self.attempt.to_string()),
                    ("outcome", outcome.as_str().to_string()),
                    ("observation", "proxy_stream".to_string()),
                ],
            );
        }
    }
}

impl Drop for NativeStreamOutcomeGuard {
    fn drop(&mut self) {
        self.finish(if self.started {
            NativeStreamOutcome::Cancelled
        } else {
            NativeStreamOutcome::Unknown
        });
    }
}

fn emit_retry_activity(
    context: Option<&StreamLogContext>,
    stage: &str,
    event: &str,
    attempt: u32,
    max_attempts: u32,
    reason_class: Option<&str>,
) {
    let Some(context) = context else {
        return;
    };
    crate::usage_events::notify_stream_retry_activity(crate::usage_events::StreamRetryActivity {
        timestamp: chrono::Utc::now().to_rfc3339(),
        stage: sanitize_diagnostic_token(stage),
        event: sanitize_diagnostic_token(event),
        attempt,
        max_attempts: (max_attempts != u32::MAX).then_some(max_attempts),
        session_id: sanitize_diagnostic_token(&context.session_id),
        model: sanitize_diagnostic_token(&context.model),
        provider_id: sanitize_diagnostic_token(&context.provider_id),
        reason_class: reason_class.map(sanitize_diagnostic_token),
        retry_after_seconds: None,
    });
}

struct StreamRetryActivityGuard {
    context: Option<StreamLogContext>,
    stream_id: String,
    retry_started: bool,
    finished: bool,
}

impl StreamRetryActivityGuard {
    fn new(context: Option<StreamLogContext>) -> Self {
        Self {
            stream_id: context
                .as_ref()
                .map(|_| uuid::Uuid::new_v4().to_string())
                .unwrap_or_default(),
            context,
            retry_started: false,
            finished: false,
        }
    }

    fn emit(
        &mut self,
        stage: &str,
        event: &str,
        attempt: u32,
        max_attempts: u32,
        reason_class: Option<&str>,
    ) {
        if !self.finished {
            match event {
                "retry_scheduled" => {
                    retries::record(RetryEvent::StreamScheduled);
                    if let Some(context) = self.context.as_ref() {
                        log_stream_retry_attempt(
                            context.request_trace.clone(),
                            &context.provider_id,
                            "stream_retry_scheduled",
                            stage,
                            attempt,
                            ("reason_class", reason_class.unwrap_or("unknown")),
                        );
                    }
                }
                "retries_exhausted" => retries::record(RetryEvent::StreamExhausted),
                _ => {}
            }
            self.retry_started |= matches!(event, "retry_scheduled" | "reconnect_failed");
            self.report(event, attempt, reason_class);
        }
        emit_retry_activity(
            self.context.as_ref(),
            stage,
            event,
            attempt,
            max_attempts,
            reason_class,
        );
    }

    fn report(&self, event: &str, attempt: u32, reason_class: Option<&str>) {
        let Some(context) = self.context.as_ref() else {
            return;
        };
        crate::watchdog::report_dev_retry_activity(
            event,
            &self.stream_id,
            &context.provider_id,
            attempt,
            reason_class,
        );
        #[cfg(test)]
        capture_test_dev_retry_activity(
            event,
            &self.stream_id,
            &context.provider_id,
            attempt,
            reason_class,
        );
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.retry_started {
            self.report("stream_finished", 0, None);
        }
    }
}

impl Drop for StreamRetryActivityGuard {
    fn drop(&mut self) {
        if self.retry_started && !self.finished {
            self.report("stream_cancelled", 0, None);
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_DEV_RETRY_PACKETS: std::cell::RefCell<Vec<Value>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn capture_test_dev_retry_activity(
    event: &str,
    stream_id: &str,
    provider_id: &str,
    attempt: u32,
    reason_class: Option<&str>,
) {
    if let Some(packet) =
        crate::watchdog::dev_retry_packet(event, stream_id, provider_id, attempt, reason_class)
    {
        TEST_DEV_RETRY_PACKETS.with(|packets| packets.borrow_mut().push(packet));
    }
}

fn classify_codex_replay_json(
    body: Option<&[u8]>,
    stage: ReconnectStage,
) -> Result<ByteStream, ReconnectFailure> {
    let Some(mut payload) = body
        .and_then(|body| serde_json::from_slice::<Value>(body).ok())
        .filter(Value::is_object)
    else {
        return Err(ReconnectFailure::unverified_codex_replay(None));
    };
    let event = if matches!(stage, ReconnectStage::CodexChatCompletions) {
        if let Some(exclusion) = terminal_continuation_exclusion("error", &payload) {
            return Err(ReconnectFailure::unverified_codex_replay(Some(
                ReconnectTerminal::from_exclusion(exclusion),
            )));
        }
        if !is_settled_chat_replay_error(&payload) {
            return Err(ReconnectFailure::unverified_codex_replay(None));
        }
        // Reuse the Chat error path after the retry heartbeat selected SSE.
        // The converter retains the original error category and retry metadata.
        Bytes::from(format!("event: error\ndata: {payload}\n\n"))
    } else {
        if let Some(terminal) = permanent_reconnect_payload(&payload) {
            return Err(ReconnectFailure::unverified_codex_replay(Some(terminal)));
        }
        if matches!(stage, ReconnectStage::NativeResponses) {
            if payload.get("object").and_then(Value::as_str) != Some("response")
                || payload.get("status").and_then(Value::as_str) != Some("failed")
                || !payload.get("error").is_some_and(Value::is_object)
                || payload.get("response").is_some()
                || payload
                    .get("type")
                    .is_some_and(|kind| kind.as_str() != Some("response.failed"))
                || payload
                    .get("incomplete_details")
                    .is_some_and(|details| !details.is_null())
                || error_conflicts_with_lifecycle(&payload)
            {
                return Err(ReconnectFailure::unverified_codex_replay(None));
            }
            // Classify the envelope the native SSE retry loop will consume.
            // Capacity evidence must come from the failed response's error.
            let failure = json!({"type": "response.failed", "response": payload});
            if !is_capacity_error_payload(&failure, None) {
                return Err(ReconnectFailure::unverified_codex_replay(None));
            }
            Bytes::from(format!("event: response.failed\ndata: {failure}\n\n"))
        } else if !matches!(stage, ReconnectStage::CodexAnthropic)
            || error_has_output(&payload)
            || payload
                .get("type")
                .is_some_and(|kind| kind.as_str() != Some("error"))
            || !["/error/type", "/error/code"].iter().any(|field| {
                payload
                    .pointer(field)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            })
        {
            return Err(ReconnectFailure::unverified_codex_replay(None));
        } else {
            payload["type"] = json!("error");
            anthropic_sse("error", &payload)
        }
    };
    Ok(Box::pin(futures::stream::once(async move { Ok(event) })))
}

pub(crate) fn error_has_output(payload: &Value) -> bool {
    payload.get("choices").is_some()
        || [
            "/response/output",
            "/output",
            "/message/content",
            "/content",
        ]
        .into_iter()
        .filter_map(|field| payload.pointer(field))
        .any(|output| !output.is_null() && !output.as_array().is_some_and(Vec::is_empty))
}

pub(crate) fn error_conflicts_with_lifecycle(payload: &Value) -> bool {
    // A response that also carries output or a non-failure lifecycle state
    // cannot prove that it is safe to retry a dispatched POST.
    error_has_output(payload)
        || payload
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| {
                (kind.starts_with("response.")
                    && !matches!(kind, "response.failed" | "response.error"))
                    || matches!(
                        kind,
                        "message_start"
                            | "message_delta"
                            | "message_stop"
                            | "content_block_start"
                            | "content_block_delta"
                            | "content_block_stop"
                    )
            })
        || [payload.get("status"), payload.pointer("/response/status")]
            .into_iter()
            .flatten()
            .any(|status| {
                !status.is_null()
                    && !matches!(status.as_str(), Some("error" | "failed"))
                    && !status
                        .as_u64()
                        .is_some_and(|code| (400..=599).contains(&code))
            })
}

pub(super) fn ambiguous_chat_capacity_error(payload: &Value) -> Option<Value> {
    (error_conflicts_with_lifecycle(payload) && is_capacity_error_payload(payload, None))
        .then(|| ReconnectTerminal::new("response_pending").error())
}

fn is_settled_chat_replay_error(payload: &Value) -> bool {
    if error_conflicts_with_lifecycle(payload) {
        return false;
    }
    let nonempty_text = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    match payload.get("error") {
        Some(error) => {
            nonempty_text(error)
                || ["type", "code", "message", "detail"]
                    .iter()
                    .any(|field| error.get(field).is_some_and(nonempty_text))
        }
        None if payload.get("type").and_then(Value::as_str) == Some("error") => {
            ["code", "message", "detail"]
                .iter()
                .any(|field| payload.get(field).is_some_and(nonempty_text))
        }
        None => false,
    }
}

/// Gate a replay of an already-dispatched Codex streaming request. HTTP 2xx
/// is not evidence that the replay produced SSE (or failed safely).
async fn inspect_codex_replay_response(
    response: ProxyResponse,
    stage: ReconnectStage,
) -> Result<ByteStream, ReconnectFailure> {
    let unverified = || ReconnectFailure::unverified_codex_replay(None);
    if crate::proxy::content_encoding::get_content_encoding(response.headers()).is_some() {
        return Err(unverified());
    }
    let mut prefix = SsePrefix::new(response.is_sse());
    let mut stream: ByteStream = Box::pin(response.bytes_stream());
    let mut prefetched = Vec::new();
    let mut json = None::<BytesMut>;
    let mut empty_chunks = 0;
    loop {
        let chunk = match stream.next().await {
            Some(Ok(chunk)) if chunk.is_empty() => {
                // Keep the deadline effective even for a stream that yields
                // empty chunks without ever returning Pending.
                empty_chunks += 1;
                if empty_chunks == 32 {
                    return Err(unverified());
                }
                continue;
            }
            Some(Ok(chunk)) => chunk,
            None => return classify_codex_replay_json(json.as_deref(), stage),
            Some(Err(_)) => return Err(unverified()),
        };
        empty_chunks = 0;
        if let Some(body) = json.as_mut() {
            if chunk.len() > RECONNECT_ERROR_BODY_LIMIT - body.len() {
                return Err(unverified());
            }
            body.extend_from_slice(&chunk);
            continue;
        }
        match prefix.push(&chunk) {
            SsePrefixMatch::NeedMore => prefetched.push(chunk),
            SsePrefixMatch::Other => return Err(unverified()),
            SsePrefixMatch::EventStream => {
                prefetched.push(chunk);
                return Ok(Box::pin(
                    futures::stream::iter(prefetched.into_iter().map(Ok)).chain(stream),
                ));
            }
            SsePrefixMatch::Json => {
                let prefix_len: usize = prefetched.iter().map(Bytes::len).sum();
                if chunk.len() > RECONNECT_ERROR_BODY_LIMIT - prefix_len {
                    return Err(unverified());
                }
                let mut body = BytesMut::with_capacity(prefix_len + chunk.len());
                for part in prefetched.drain(..) {
                    body.extend_from_slice(&part);
                }
                body.extend_from_slice(&chunk);
                json = Some(body);
            }
        }
    }
}

impl StreamReconnector {
    #[cfg(test)]
    pub fn new(
        connect: Box<dyn Fn() -> TestConnectFuture + Send + Sync>,
        first_byte_timeout: Duration,
    ) -> Self {
        Self::new_with_retry_attempt(
            Box::new(move |_| {
                let connect = connect();
                Box::pin(async move { connect.await.map_err(Into::into) })
            }),
            first_byte_timeout,
        )
    }

    pub(crate) fn new_with_retry_attempt(connect: ConnectFn, first_byte_timeout: Duration) -> Self {
        Self {
            connect,
            admission: None,
            first_byte_timeout,
            upstream_idle_timeout: Duration::ZERO,
            max_retries: STREAM_MAX_RETRIES,
            capacity_retry_enabled: false,
            capacity_retry_max_wait: Duration::ZERO,
            unlimited_reconnects: None,
            codex_responses_retry_window: None,
            codex_chat_bridge: false,
        }
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries.min(STREAM_MAX_RETRIES);
        self
    }

    pub(in crate::proxy) fn with_codex_admission(
        mut self,
        admission: Option<Arc<CodexAdmissionRetryHandle>>,
    ) -> Self {
        self.admission = admission;
        self
    }

    fn codex_admission(&self) -> Option<&Arc<CodexAdmissionRetryHandle>> {
        self.admission.as_ref()
    }

    pub(crate) fn with_upstream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.upstream_idle_timeout = timeout;
        self
    }

    fn keepalive_interval(&self) -> Duration {
        if self.upstream_idle_timeout.is_zero() {
            KEEPALIVE_INTERVAL
        } else {
            KEEPALIVE_INTERVAL.min((self.upstream_idle_timeout / 2).max(Duration::from_millis(1)))
        }
    }

    pub fn with_capacity_retry(mut self, enabled: bool) -> Self {
        self.capacity_retry_enabled = enabled;
        self
    }

    /// Bound every capacity wait to `max_wait` (zero disables the cap).
    pub fn with_capacity_retry_max_wait(mut self, max_wait: Duration) -> Self {
        self.capacity_retry_max_wait = max_wait;
        self
    }

    pub(crate) fn for_codex_responses(
        reconnector: Option<Self>,
    ) -> (Option<Self>, Option<CodexResponsesRetryWindow>) {
        match reconnector {
            Some(reconnector) if reconnector.capacity_retry_enabled => {
                let window = CodexResponsesRetryWindow::new();
                let reconnector = reconnector.with_codex_responses_retry_window(window.clone());
                (Some(reconnector), Some(window))
            }
            other => (other, None),
        }
    }

    fn with_codex_responses_retry_window(mut self, window: CodexResponsesRetryWindow) -> Self {
        self.codex_responses_retry_window = Some(window);
        self
    }

    pub(crate) fn for_codex_chat_responses(
        reconnector: Option<Self>,
    ) -> (Option<Self>, Option<CodexResponsesRetryWindow>) {
        let (mut reconnector, retry_window) = Self::for_codex_responses(reconnector);
        if let Some(reconnector) = reconnector.as_mut() {
            reconnector.codex_chat_bridge = true;
        }
        (reconnector, retry_window)
    }

    fn chat_reconnect_stage(&self) -> ReconnectStage {
        if self.codex_chat_bridge {
            ReconnectStage::CodexChatCompletions
        } else {
            ReconnectStage::ChatCompletions
        }
    }

    fn capacity_dispatch_deadline(&self) -> Option<tokio::time::Instant> {
        self.codex_responses_retry_window
            .as_ref()
            .map(CodexResponsesRetryWindow::dispatch_deadline)
    }

    pub(crate) fn with_unlimited_reconnects(
        mut self,
        enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.unlimited_reconnects = Some(Box::new(enabled));
        self
    }

    fn unlimited(&self) -> bool {
        self.max_retries > 0
            && self
                .unlimited_reconnects
                .as_ref()
                .is_some_and(|enabled| enabled())
    }

    fn retry_limit(&self) -> u32 {
        if self.unlimited() {
            u32::MAX
        } else {
            self.max_retries
        }
    }

    fn exhausted(&self, attempts: u32, wait: &ReconnectWaitState, long_wait: bool) -> bool {
        !self.unlimited() && (attempts >= self.max_retries || wait.exhausted(long_wait))
    }

    async fn connect(
        &self,
        attempt: StreamRetryAttempt,
    ) -> Result<ProxyResponse, ReconnectFailure> {
        let diagnostic = crate::proxy::error_journal::Context::new(
            "responses_reconnect",
            &http::HeaderMap::new(),
        );
        let result = async {
            if self.first_byte_timeout.is_zero() {
                (self.connect)(attempt).await
            } else {
                tokio::time::timeout(self.first_byte_timeout, (self.connect)(attempt))
                    .await
                    .map_err(|_| {
                        // The factory can have sent a POST. No headers means
                        // we cannot distinguish an unsent request from a live turn.
                        ProxyError::ResponsePending(format!(
                            "Responses stream reconnect received no headers within {}s",
                            self.first_byte_timeout.as_secs()
                        ))
                    })?
            }
        }
        .await;
        let outcome = match result {
            Ok(response) => {
                if let Some(admission) = &self.admission {
                    admission.observe_response(&response);
                }
                let response = diagnostic.observe(response);
                if response.status().is_success() {
                    Ok(response)
                } else {
                    Err(
                        ReconnectFailure::from_response(response, self.capacity_retry_enabled)
                            .await,
                    )
                }
            }
            Err(ConnectError::CapacityDispatchDeadline) => {
                Err(ReconnectFailure::capacity_dispatch_deadline())
            }
            Err(ConnectError::Proxy(error)) => {
                diagnostic.failed(&error);
                if matches!(&error, ProxyError::ForwardFailed(detail) if is_dns_resolution_detail(detail))
                {
                    if let Some(admission) = &self.admission {
                        admission.note_dns_resolution_failure();
                    }
                }
                Err(ReconnectFailure::from_error(
                    &error,
                    self.capacity_retry_enabled,
                ))
            }
        };
        if let Err(failure) = &outcome {
            if failure.is_gateway_capacity_pressure() {
                if let Some(admission) = &self.admission {
                    admission.note_provider_capacity_limit().await;
                }
            }
        }
        outcome
    }

    /// Run one already-scheduled attempt with the same backoff, keepalive, and
    /// failed-attempt accounting for every wire protocol. Callers retain their
    /// semantic replay gates and translate heartbeats/terminal errors themselves.
    fn connect_with_keepalives<'a>(
        &'a self,
        wait: &'a mut ReconnectWaitState,
        activity: &'a mut StreamRetryActivityGuard,
        reconnect_stage: ReconnectStage,
        attempt: u32,
        long_wait: bool,
        capacity_retry: bool,
    ) -> impl Stream<Item = ReconnectProgress> + Send + 'a {
        async_stream::stream! {
            let stage = reconnect_stage.diagnostic_name();
            if let Some(admission) = &self.admission {
                admission.release_for_retry().await;
            }
            let keepalive_interval = self.keepalive_interval();
            let prior_delay = wait.total_delay;
            let dispatch_deadline = capacity_retry.then(|| self.capacity_dispatch_deadline()).flatten();
            let capacity_cap = capacity_retry.then_some(self.capacity_retry_max_wait);
            let Some(delay) = wait.plan_delay(attempt, long_wait, self.unlimited(), dispatch_deadline, capacity_cap) else {
                activity.emit(stage, "reconnect_skipped", attempt, self.retry_limit(), Some(CODEX_RESPONSES_CAPACITY_DEADLINE));
                yield ReconnectProgress::Finished(Err(ReconnectFailure::capacity_dispatch_deadline()));
                return;
            };
            let wake_at = tokio::time::Instant::now() + delay;
            wait.commit_delay(long_wait, delay);
            // A cold scheduled retry must reach the downstream before either
            // sleeping or refreshing credentials/dispatching another request.
            yield ReconnectProgress::Heartbeat;
            let requires_unlimited = attempt > self.max_retries
                || prior_delay >= wait.budget(long_wait)
                || wait.total_delay > wait.budget(long_wait);
            while !requires_unlimited || self.unlimited() {
                let now = tokio::time::Instant::now();
                if now >= wake_at {
                    break;
                }
                tokio::time::sleep_until((now + keepalive_interval).min(wake_at)).await;
                if tokio::time::Instant::now() < wake_at {
                    yield ReconnectProgress::Heartbeat;
                }
            }

            if requires_unlimited && !self.unlimited() {
                // Let the caller report its ordinary bounded exhaustion. No
                // upstream request was sent and no terminal rejection occurred.
                yield ReconnectProgress::Finished(Err(ReconnectFailure {
                    reason: "unlimited reconnects disabled".to_string(),
                    reason_class: "unlimited_reconnects_disabled",
                    terminal: None,
                    upstream_status: None,
                    retry_after: None,
                    long_wait_capacity: false,
                    capacity_retryable: true,
                }));
                return;
            }

            if dispatch_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                activity.emit(stage, "reconnect_skipped", attempt, self.retry_limit(), Some(CODEX_RESPONSES_CAPACITY_DEADLINE));
                yield ReconnectProgress::Finished(Err(ReconnectFailure::capacity_dispatch_deadline()));
                return;
            }

            let retry_attempt = StreamRetryAttempt {
                trace_and_provider: activity.context.as_ref().map(|context| {
                    (context.request_trace.clone(), context.provider_id.clone())
                }),
                stage,
                attempt,
                dispatch_deadline,
            };
            let connect = async {
                if let Some(admission) = &self.admission {
                    let acquire = admission.reacquire_before_send();
                    let result = if let Some(deadline) = dispatch_deadline {
                        tokio::time::timeout_at(deadline, acquire)
                            .await
                            .map_err(|_| ReconnectFailure::capacity_dispatch_deadline())?
                    } else {
                        acquire.await
                    };
                    result.map_err(|error| ReconnectFailure::from_error(&error, self.capacity_retry_enabled))?;
                }
                let response = self.connect(retry_attempt).await?;
                let status = response.status().as_u16();
                if !reconnect_stage.verifies_codex_sse() {
                    return Ok((Box::pin(response.bytes_stream()) as ByteStream, status));
                }
                // Use one absolute window for the entire prefix/JSON probe.
                // Keepalive polling must not reset it on a fragmented body.
                let timeout = if self.first_byte_timeout.is_zero() {
                    UPSTREAM_SILENCE_KEEPALIVE_LIMIT
                } else {
                    self.first_byte_timeout
                };
                tokio::time::timeout(timeout, inspect_codex_replay_response(response, reconnect_stage))
                    .await
                    .unwrap_or_else(|_| Err(ReconnectFailure::unverified_codex_replay(None)))
                    .map(|stream| (stream, status))
            };
            futures::pin_mut!(connect);
            let result = loop {
                match tokio::time::timeout(keepalive_interval, connect.as_mut()).await {
                    Ok(result) => break result,
                    Err(_) => yield ReconnectProgress::Heartbeat,
                }
            };
            if result.is_err() {
                if let Some(admission) = &self.admission {
                    admission.release_for_retry().await;
                }
            }
            match &result {
                Ok(_) => activity.emit(stage, "reconnected", attempt, self.retry_limit(), None),
                Err(failure) if failure.reason_class == CODEX_RESPONSES_CAPACITY_DEADLINE => {
                    activity.emit(stage, "reconnect_skipped", attempt, self.retry_limit(), Some(CODEX_RESPONSES_CAPACITY_DEADLINE));
                }
                Err(failure) => {
                    activity.emit(
                        stage,
                        "reconnect_failed",
                        attempt,
                        self.retry_limit(),
                        Some(failure.reason_class),
                    );
                    if failure.terminal.is_none() {
                        wait.record(failure);
                    }
                }
            }
            yield ReconnectProgress::Finished(result);
        }
    }
}

/// Reconnect raw Anthropic Messages SSE before the Responses converter.
///
/// Replay is allowed only before semantic output. Capacity and transport
/// failures use one shared retry budget; they only differ in classification
/// and delay. The converter retains its state across reconnects so repeated
/// scaffolding does not duplicate lifecycle events. Chat streams use their
/// dedicated wrapper below.
pub(crate) fn create_resilient_anthropic_upstream_sse_stream(
    initial: ByteStream,
    reconnector: Option<StreamReconnector>,
    capacity_retry_enabled: bool,
    log_context: Option<StreamLogContext>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut retry_activity = StreamRetryActivityGuard::new(log_context.clone());
        let mut current = Some(initial);
        let mut semantic_output_seen = false;
        let mut retry_attempt = 0u32;
        let mut retry_wait = ReconnectWaitState::default();
        let mut long_wait_capacity_mode = false;

        'attempts: loop {
            let Some(mut stream) = current.take() else { break };
            let mut frames = BoundedSseFrames::default();
            let mut swallowed_capacity_block: Option<Bytes> = None;
            let mut failure_reason: Option<String> = None;
            let mut upstream_idle = UpstreamSseIdle::new(reconnector.as_ref());
            let mut established = retry_attempt > 0;

            'read: loop {
                let item = match upstream_idle.read(&mut stream, established).await {
                    UpstreamRead::Item(item) => item,
                    UpstreamRead::Keepalive => {
                        yield Ok(Bytes::from_static(STREAM_KEEPALIVE_COMMENT));
                        continue;
                    }
                };
                let Some(item) = item else {
                    let pending = frames.take_pending();
                    if !pending.is_empty() {
                        // 不能验证残块是否只是脚手架；原样发出并关闭重放通道。
                        semantic_output_seen = true;
                        yield Ok(pending);
                        break 'read;
                    } else if semantic_output_seen {
                        // A clean EOF after semantic output is owned by the
                        // downstream converter; do not reinterpret it as a
                        // pre-semantic retry failure.
                        break 'read;
                    } else {
                        failure_reason = Some("upstream SSE ended before semantic output".into());
                        break 'read;
                    }
                };
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        if semantic_output_seen || !frames.take_pending().is_empty() {
                            retry_activity.finish();
                            yield Err(error);
                            break 'attempts;
                        }
                        failure_reason =
                            Some(format!("upstream SSE transport error: {error}"));
                        break 'read;
                    }
                };
                let mut input = chunk.as_ref();
                while let Some(frame) = frames.read(&mut input) {
                    let SseFrame::Complete(block) = frame else {
                        retry_activity.finish();
                        yield Ok(ReconnectTerminal::new("upstream_sse_frame_too_large").anthropic());
                        break 'attempts;
                    };
                    let (response_event, payload) = raw_responses_sse_event_and_payload(&block);
                    let event = payload
                        .as_ref()
                        .and_then(|payload| payload.get("type"))
                        .and_then(Value::as_str)
                        .or(response_event.as_deref());
                    let is_error = matches!(
                        response_event.as_deref(),
                        Some("error" | "response.error" | "response.failed")
                    ) || payload.as_ref().is_some_and(|payload| payload.get("error").is_some());
                    let capacity_failure = is_error
                        && payload.as_ref().is_some_and(|payload| is_capacity_error_payload(payload, None));
                    let conflicting_error = capacity_failure && (payload
                        .as_ref()
                        .is_some_and(error_conflicts_with_lifecycle)
                        || !matches!(event, None | Some("error" | "response.error" | "response.failed")));
                    if conflicting_error {
                        retry_activity.finish();
                        yield Ok(ReconnectTerminal::new("response_pending").anthropic());
                        break 'attempts;
                    }
                    let gateway_capacity_pressure = is_error
                        && payload
                            .as_ref()
                            .is_some_and(is_gateway_capacity_pressure_payload);
                    if gateway_capacity_pressure {
                        if let Some(admission) =
                            admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                        {
                            admission.note_provider_capacity_limit().await;
                        }
                    }
                    if capacity_retry_enabled
                        && !semantic_output_seen
                        && capacity_failure
                        && !gateway_capacity_pressure
                    {
                        let long_wait_capacity = payload
                            .as_ref()
                            .is_some_and(capacity_error_requires_long_wait);
                        long_wait_capacity_mode |= long_wait_capacity;
                        swallowed_capacity_block = Some(block);
                        failure_reason = Some("upstream reported model capacity pressure".into());
                        break 'read;
                    }
                    semantic_output_seen |= !raw_sse_block_is_comment(&block)
                        && !matches!(event, Some("message_start" | "ping" | "error"));
                    let terminal = matches!(event, Some("message_stop" | "error"));
                    if terminal {
                        retry_activity.finish();
                        if event == Some("message_stop") {
                            if let Some(admission) =
                                admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                            {
                                admission.note_stream_completed().await;
                            }
                        }
                    }
                    established = true;
                    yield Ok(block);
                    if terminal {
                        break 'attempts;
                    }
                }
                if swallowed_capacity_block.is_some() {
                    break;
                }
            }

            let Some(mut reason) = failure_reason else {
                break;
            };
            drop(stream);
            let mut is_capacity_retry = swallowed_capacity_block.is_some();
            let Some(reconnector) = reconnector.as_ref() else {
                retry_activity.finish();
                if let Some(capacity_block) = swallowed_capacity_block {
                    yield Ok(capacity_block);
                } else {
                    yield Err(std::io::Error::other(reason));
                }
                break;
            };
            if semantic_output_seen && !is_capacity_retry {
                retry_activity.finish();
                yield Err(std::io::Error::other(reason));
                break;
            }

            let retry_limit = reconnector.retry_limit();
            loop {
                if reconnector.exhausted(retry_attempt, &retry_wait, long_wait_capacity_mode) {
                    let exhausted_class = if is_capacity_retry {
                        "capacity_retry_exhausted"
                    } else {
                        "transport_retry_exhausted"
                    };
                    retry_activity.emit(
                        "anthropic_messages",
                        "retries_exhausted",
                        retry_attempt,
                        retry_limit,
                        Some(exhausted_class),
                    );
                    retry_activity.finish();
                    if let Some(capacity_block) = swallowed_capacity_block {
                        yield Ok(capacity_block);
                    } else {
                        yield Err(std::io::Error::other(reason));
                    }
                    break 'attempts;
                }

                retry_attempt = retry_attempt.saturating_add(1);
                retry_activity.emit(
                    "anthropic_messages",
                    "retry_scheduled",
                    retry_attempt,
                    retry_limit,
                    Some(if is_capacity_retry {
                        "capacity_pressure"
                    } else {
                        "stream_interrupted"
                    }),
                );
                if is_capacity_retry {
                    if let Some(context) = log_context.as_ref() {
                        crate::proxy::codex_router_log::append_event(
                            "capacity_retry",
                            &[
                                ("stage", "AnthropicMessages".to_string()),
                                ("session", context.session_id.clone()),
                                ("model", context.model.clone()),
                                ("provider", context.provider_id.clone()),
                                ("attempt", retry_attempt.to_string()),
                            ],
                        );
                    }
                }
                // A comment is valid before message_start and protects cold retries too.
                let connect_result = {
                    let progress = reconnector.connect_with_keepalives(
                        &mut retry_wait,
                        &mut retry_activity,
                        ReconnectStage::CodexAnthropic,
                        retry_attempt,
                        is_capacity_retry && long_wait_capacity_mode,
                        is_capacity_retry,
                    );
                    futures::pin_mut!(progress);
                    loop {
                        match progress.next().await.expect("reconnect attempt reports its result") {
                            ReconnectProgress::Heartbeat => yield Ok(Bytes::from_static(STREAM_KEEPALIVE_COMMENT)),
                            ReconnectProgress::Finished(result) => break result,
                        }
                    }
                };
                match connect_result {
                    Ok((stream, _)) => {
                        current = Some(stream);
                        continue 'attempts;
                    }
                    Err(failure) => {
                        reason = failure.reason.clone();
                        if let Some(terminal) = failure.terminal {
                            retry_activity.finish();
                            yield Ok(terminal.anthropic());
                            break 'attempts;
                        }
                        if failure.reason_class == CODEX_RESPONSES_CAPACITY_DEADLINE {
                            retry_activity.finish();
                            if let Some(block) = swallowed_capacity_block {
                                yield Ok(block);
                            } else {
                                yield Ok(ReconnectTerminal::capacity_wait_exceeded().anthropic());
                            }
                            break 'attempts;
                        }
                        if is_capacity_retry && !failure.capacity_retryable {
                            retry_activity.finish();
                            yield Ok(ReconnectTerminal::new("capacity_retry_stopped").anthropic());
                            break 'attempts;
                        }
                        is_capacity_retry |= failure.confirms_capacity();
                    }
                }
            }
        }
        retry_activity.finish();
    }
}

/// Codex CLI 的标称退避序列（无抖动）：200/400/800/1600/3200ms。
fn backoff_delay(attempt: u32) -> Duration {
    Duration::from_millis(200u64 << attempt.saturating_sub(1).min(4))
}

#[cfg(test)]
thread_local! {
    static NATIVE_SSE_JSON_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static NATIVE_SSE_TYPE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// IgnoredAny skips numeric range and nesting validation. Use the same
// deserialize_any recursion as Value while discarding unneeded values.
struct StrictIgnoredValue;

impl<'de> serde::Deserialize<'de> for StrictIgnoredValue {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(Self)
    }
}

impl<'de> serde::de::Visitor<'de> for StrictIgnoredValue {
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a valid JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_bool<E: serde::de::Error>(self, _value: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E: serde::de::Error>(self, _value: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<S: serde::de::SeqAccess<'de>>(self, mut items: S) -> Result<Self, S::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut fields: M) -> Result<Self, M::Error> {
        while fields.next_entry::<Self, Self>()?.is_some() {}
        Ok(self)
    }
}

// Event selection historically accepts an earlier, complete data record before
// a named event. Inspect only its type, skipping large response/tool fields.
fn data_line_event_type(data: &str) -> Option<String> {
    struct EventType;
    impl<'de> serde::de::Visitor<'de> for EventType {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an SSE JSON object")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut fields: M,
        ) -> Result<Self::Value, M::Error> {
            let mut kind = None;
            while let Some(key) = fields.next_key::<String>()? {
                if key == "type" {
                    let value: Value = fields.next_value()?;
                    kind = value.as_str().map(str::to_owned);
                } else {
                    fields.next_value::<StrictIgnoredValue>()?;
                }
            }
            Ok(kind)
        }
    }

    #[cfg(test)]
    NATIVE_SSE_TYPE_PARSES.with(|count| count.set(count.get() + 1));
    let mut decoder = serde_json::Deserializer::from_str(data);
    let kind = serde::de::Deserializer::deserialize_map(&mut decoder, EventType).ok()?;
    decoder.end().ok()?;
    kind
}

/// 读取原始 Responses SSE block 的事件名；注释或不含事件名的 block 返回 `None`。
fn raw_responses_sse_event_name(block: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(block).ok()?;
    for line in text.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            return Some(event.trim().to_string());
        }
        if let Some(data) = strip_sse_field(line, "data") {
            if let Some(kind) = data_line_event_type(data) {
                return Some(kind);
            }
        }
    }
    None
}

fn parse_raw_responses_sse_payload(data: &str) -> Option<Value> {
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return None;
    }
    #[cfg(test)]
    NATIVE_SSE_JSON_PARSES.with(|count| count.set(count.get() + 1));
    serde_json::from_str(data).ok()
}

fn raw_responses_sse_event_and_payload(block: &[u8]) -> (Option<String>, Option<Value>) {
    let (event, payload, _) = inspect_raw_responses_sse_block(block, false);
    (event, payload)
}

fn inspect_raw_responses_sse_block(
    block: &[u8],
    track_usage: bool,
) -> (Option<String>, Option<Value>, bool) {
    let Ok(text) = std::str::from_utf8(block) else {
        return (None, None, false);
    };
    let mut event_name = None;
    let mut data = None::<Cow<'_, str>>;
    let mut data_before_event = false;
    let mut multiline = false;
    for line in text.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            event_name.get_or_insert(event.trim());
        } else if let Some(line) = strip_sse_field(line, "data") {
            if let Some(data) = data.as_mut() {
                let joined = data.to_mut();
                joined.push('\n');
                joined.push_str(line);
                multiline = true;
            } else {
                data = Some(Cow::Borrowed(line));
                data_before_event = event_name.is_none();
            }
        }
    }

    let payload = data.as_deref().and_then(parse_raw_responses_sse_payload);
    let event_name = if multiline && data_before_event {
        raw_responses_sse_event_name(block)
    } else {
        if data_before_event {
            event_name = payload
                .as_ref()
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
                .or(event_name);
        }
        event_name.map(str::to_string)
    };
    let collect_usage = track_usage
        && (event_name
            .as_deref()
            .is_some_and(super::super::response_processor::is_codex_sse_failure_event)
            || data
                .as_deref()
                .is_some_and(super::super::handler_config::codex_stream_usage_event_filter));
    (event_name, payload, collect_usage)
}

#[cfg(test)]
fn raw_responses_sse_payload(block: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(block).ok()?;
    let data = text
        .lines()
        .filter_map(|line| strip_sse_field(line, "data"))
        .collect::<Vec<_>>()
        .join("\n");
    parse_raw_responses_sse_payload(&data)
}

/// 判断上游错误是否明确属于模型容量/服务器过载，而不是额度、认证或一般参数错误。
///
/// 类型码是强信号；文案只接受明确的容量语义。泛化的 `please try again later`
/// 或 5xx HTTP 状态不足以证明容量压力，避免把未知网关故障或业务错误误重放。
pub(crate) fn is_capacity_error_payload(
    payload: &Value,
    _status: Option<http::StatusCode>,
) -> bool {
    // The shared terminal classifier owns all permanent-error precedence,
    // including the narrow temporary-usage exception. Never let capacity text
    // reinterpret an authentication, permission, cancellation, or hard quota.
    if permanent_reconnect_payload(payload).is_some() {
        return false;
    }
    let temporary_usage_limit = is_retryable_usage_limit_payload(payload);
    let error = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    let error_type = format!(
        "{} {}",
        error.get("type").and_then(Value::as_str).unwrap_or(""),
        error.get("code").and_then(Value::as_str).unwrap_or("")
    )
    .to_ascii_lowercase();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| payload.get("message").and_then(Value::as_str))
        .or_else(|| payload.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let overload_type = [
        "server_is_overloaded",
        "slow_down",
        "overloaded_error",
        "model_at_capacity",
        "capacity_exceeded",
    ]
    .iter()
    .any(|marker| error_type.contains(marker));
    let explicit_capacity_message = [
        "selected model is at capacity",
        "model is at capacity",
        "servers are currently overloaded",
        "currently experiencing high demand",
    ]
    .iter()
    .any(|marker| message.contains(marker));
    let explicit_concurrency_message = [
        "concurrent limit reached",
        "concurrency limit reached",
        "concurrent request limit",
        "concurrent requests limit",
        "too many concurrent requests",
        "maximum concurrent requests",
        "maximum number of concurrent requests",
        "concurrent usage limit",
    ]
    .iter()
    .any(|marker| message.contains(marker));
    if temporary_usage_limit {
        return true;
    }
    overload_type
        || has_gateway_capacity_pressure_code(error)
        || explicit_capacity_message
        || explicit_concurrency_message
}

/// Only the exact typed gateway codes prove capacity pressure without an
/// English message. Permanent-error checks remain ahead of every caller.
fn gateway_capacity_pressure_code(error: &Value) -> Option<&'static str> {
    let code = error.get("code").and_then(Value::as_str)?.trim();
    if code.eq_ignore_ascii_case("gateway_concurrency_limit") {
        Some("gateway_concurrency_limit")
    } else if code.eq_ignore_ascii_case("gateway_queue_full") {
        Some("gateway_queue_full")
    } else {
        None
    }
}

fn has_gateway_capacity_pressure_code(error: &Value) -> bool {
    gateway_capacity_pressure_code(error).is_some()
}

fn gateway_capacity_pressure_payload_code(payload: &Value) -> Option<&'static str> {
    if permanent_reconnect_payload(payload).is_some() {
        return None;
    }
    let error = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    gateway_capacity_pressure_code(error)
}

pub(crate) fn has_gateway_capacity_code(payload: &Value) -> bool {
    let error = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    gateway_capacity_pressure_code(error).is_some()
}

/// Whether the payload is a non-permanent provider concurrency/queue
/// rejection that must cut the shared route budget and enter cooldown instead
/// of replaying.
pub(crate) fn is_gateway_capacity_pressure_payload(payload: &Value) -> bool {
    gateway_capacity_pressure_payload_code(payload).is_some()
}

/// Use the same narrow temporary-usage exception as the terminal classifier
/// and Desktop continuation; extraction paths and marker precedence belong to
/// the canonical policy instead of a second capacity-only vocabulary.
pub(crate) fn is_retryable_usage_limit_payload(payload: &Value) -> bool {
    super::codex_terminal::is_retryable_usage_limit_payload(payload)
}

/// Whether an otherwise replayable capacity error explicitly asks the caller
/// to wait for a high-demand/concurrency window to clear.
pub(crate) fn capacity_error_requires_long_wait(payload: &Value) -> bool {
    if permanent_reconnect_payload(payload).is_some() {
        return false;
    }
    if is_retryable_usage_limit_payload(payload) {
        return true;
    }
    let error = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    if has_gateway_capacity_pressure_code(error) {
        return true;
    }
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| payload.get("message").and_then(Value::as_str))
        .or_else(|| payload.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    [
        "currently experiencing high demand",
        "servers are currently overloaded",
        "concurrent limit reached",
        "concurrency limit reached",
        "concurrent request limit",
        "concurrent requests limit",
        "too many concurrent requests",
        "maximum concurrent requests",
        "maximum number of concurrent requests",
        "concurrent usage limit",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

pub(crate) fn is_capacity_error_response(status: http::StatusCode, body: Option<&str>) -> bool {
    let Some(body) = body.filter(|body| !body.trim().is_empty()) else {
        // A gateway status alone does not identify capacity pressure. Replaying
        // a bodyless 502/503/504 can amplify an outage and may replay a request
        // whose processing state is unknown.
        return false;
    };
    let payload =
        serde_json::from_str::<Value>(body).unwrap_or_else(|_| json!({ "message": body }));
    is_capacity_error_payload(&payload, Some(status))
}

fn native_responses_empty_progress(event: Option<&str>, payload: Option<&Value>) -> bool {
    let status = match event {
        Some("response.queued") => "queued",
        Some("response.in_progress") => "in_progress",
        _ => return false,
    };
    let Some(payload) = payload else {
        return false;
    };
    payload.get("type").and_then(Value::as_str) == event
        && payload.pointer("/response/status").and_then(Value::as_str) == Some(status)
        && payload
            .pointer("/response/id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
        && payload
            .pointer("/response/output")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && payload
            .pointer("/response/error")
            .is_none_or(Value::is_null)
}

struct NativeResponsesSseErrorDiagnostic {
    event_name: String,
    error_type: String,
    message_class: &'static str,
    message_hash: String,
}

/// 从原生 Responses SSE 错误事件提取不含正文的诊断摘要。
///
/// 上游可能把错误放在 `/error`、`/response/error`，也可能只给事件名。日志只
/// 保存固定类别、受限 error type 和消息 hash，避免把 prompt、策略文本或 token
/// 写入本机日志。
fn native_responses_sse_error_diagnostic(
    block: &[u8],
    payload: Option<&Value>,
) -> Option<NativeResponsesSseErrorDiagnostic> {
    let text = std::str::from_utf8(block).ok()?;
    let event_name = text
        .lines()
        .rev()
        .find_map(|line| strip_sse_field(line, "event").map(str::trim))
        .or_else(|| {
            payload
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
        })?;
    if !matches!(event_name, "response.failed" | "error" | "response.error") {
        return None;
    }

    let error = payload.and_then(|value| {
        value
            .pointer("/response/error")
            .or_else(|| value.get("error"))
    });
    let error_type = error
        .and_then(|error| {
            error
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| error.get("code").and_then(Value::as_str))
        })
        .map(sanitize_diagnostic_token)
        .unwrap_or_else(|| "upstream_error".to_string());
    let message = error
        .and_then(|error| error.get("message").and_then(Value::as_str))
        .or_else(|| {
            payload
                .and_then(|value| value.get("message"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let lower = format!("{} {}", error_type, message).to_ascii_lowercase();
    let message_class = if lower.contains("policy")
        || lower.contains("safety")
        || lower.contains("moderation")
        || lower.contains("violat")
        || lower.contains("invalid prompt")
    {
        "policy_or_safety"
    } else {
        "upstream_error"
    };
    let digest = Sha256::digest(message.as_bytes());
    let message_hash = hex::encode(digest)[..16].to_string();

    Some(NativeResponsesSseErrorDiagnostic {
        event_name: event_name.to_string(),
        error_type,
        message_class,
        message_hash,
    })
}

pub(crate) fn sanitize_diagnostic_token(value: &str) -> String {
    let token: String = value
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        })
        .take(64)
        .collect();
    if token.is_empty() {
        "upstream_error".to_string()
    } else {
        token
    }
}

fn log_native_responses_sse_error(
    context: &StreamLogContext,
    block: &[u8],
    payload: Option<&Value>,
    attempt: u32,
) {
    let Some(diagnostic) = native_responses_sse_error_diagnostic(block, payload) else {
        return;
    };
    if let Some(payload) = payload {
        let error = payload
            .pointer("/response/error")
            .or_else(|| payload.get("error"))
            .unwrap_or(payload);
        crate::proxy::codex_error_capture::capture_at(
            &crate::config::get_app_config_dir(),
            &context.session_id,
            &diagnostic.event_name,
            error,
            chrono::Utc::now().timestamp(),
        );
    }
    append_stream_diagnostic(
        "upstream_sse_error",
        &[
            ("stage", "native_responses".to_string()),
            ("trace", context.request_trace.clone()),
            ("session", context.session_id.clone()),
            ("model", context.model.clone()),
            ("provider", context.provider_id.clone()),
            ("sse_event", diagnostic.event_name),
            ("error_type", diagnostic.error_type),
            ("message_class", diagnostic.message_class.to_string()),
            ("message_hash", diagnostic.message_hash),
            ("attempt", attempt.to_string()),
        ],
    );
}

fn normalize_native_responses_failure(
    mut frame: NativeResponsesFrame,
    event_name: Option<&str>,
    response_id: Option<&str>,
) -> NativeResponsesFrame {
    // Preserve the provider frame while filling the name for Cockpit accounting.
    if frame.collect_usage {
        if let (Some(event), Some(payload)) = (
            event_name
                .filter(|name| super::super::response_processor::is_codex_sse_failure_event(name)),
            frame.payload.as_mut(),
        ) {
            frame.failure = Some(FailureCause::upstream_response(
                FailureSource::UpstreamSse,
                event,
                payload,
            ));
            super::super::response_processor::project_sse_type(event, payload);
        }
    }
    let Some(event_name @ ("error" | "response.error")) = event_name else {
        return frame;
    };
    let Some(payload) = frame.payload.as_ref() else {
        return frame;
    };
    let original = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    if !original.is_object() && terminal_continuation_exclusion(event_name, payload).is_none() {
        return frame;
    }
    let mut error = serde_json::Map::new();
    for field in ["type", "code", "message", "param"] {
        if let Some(value) = original.get(field) {
            error.insert(field.to_string(), value.clone());
        }
    }
    let error = preserve_responses_terminal_error(event_name, payload, Value::Object(error));
    let mut normalized = native_responses_failure_with_metadata(payload, response_id, error);
    normalized.failure = frame.failure;
    normalized
}

fn native_responses_failure_with_metadata(
    payload: &Value,
    response_id: Option<&str>,
    error: Value,
) -> NativeResponsesFrame {
    let mut response = json!({"status":"failed","error":error});
    for field in ["id", "model", "usage"] {
        if let Some(value) = payload
            .get("response")
            .and_then(|response| response.get(field))
        {
            response[field] = value.clone();
        }
    }
    if let Some(id) = response_id {
        if response.get("id").and_then(Value::as_str).is_none() {
            response["id"] = json!(id);
        }
    }
    let mut failure = json!({"type":"response.failed","response":response});
    if let Some(sequence) = payload.get("sequence_number") {
        failure["sequence_number"] = sequence.clone();
    }
    NativeResponsesFrame::failure(failure)
}

#[cfg(test)]
fn native_responses_client_failure(
    block: Bytes,
    event_name: Option<&str>,
    payload: Option<&Value>,
    response_id: Option<&str>,
) -> Bytes {
    normalize_native_responses_failure(
        NativeResponsesFrame::new(block, payload.cloned(), true),
        event_name,
        response_id,
    )
    .bytes
}

pub(crate) fn raw_sse_block_is_comment(block: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(block) else {
        return false;
    };
    let mut comment_seen = false;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if !line.starts_with(':') {
            return false;
        }
        comment_seen = true;
    }
    comment_seen
}

fn native_responses_transport_error_message(error: &std::io::Error) -> &'static str {
    let chain = crate::proxy::error::error_chain_message(error).to_ascii_lowercase();
    let cause = FailureCause::transport_chain(&chain);
    if cause
        .code
        .is_some_and(|code| code.as_str() == "upstream_chunked_eof")
    {
        "上游响应流连接提前关闭（HTTP 分块响应未完整结束），请检查网络或代理后重试"
    } else if error.kind() == std::io::ErrorKind::TimedOut
        || chain.contains("timed out")
        || chain.contains("timeout")
    {
        "上游响应流读取超时，请检查网络或代理后重试"
    } else {
        "上游响应流传输中断，请检查网络或代理后重试"
    }
}

/// 中途截断 / 协议拒绝的终态事件：发 `event: response.failed`。
///
/// Codex 客户端按 JSON `type` 字段分派（而非 SSE 事件名）：裸 `event: error`
/// （kind="error"）在客户端无分支、被静默丢弃，客户端只能回退到通用的
/// "stream closed before response.completed"，这里记录的具体原因随之丢失。
/// `response.failed` 分支会读取 `response.error`；只要 `code` 不命中客户端的
/// 确定性分类（context_length_exceeded、insufficient_quota、cyber_policy 等），
/// 就会被映射为可重试的 stream error，并把具体 `message` 保留到
/// `stream_max_retries` 耗尽后呈现。因此本函数不得复用客户端分类的 code 值。
fn native_responses_failed_terminal_sse(
    response_id: Option<&str>,
    code: &str,
    message: &str,
) -> NativeResponsesFrame {
    native_responses_failure_with_error(response_id, json!({"code": code, "message": message}))
}

fn native_responses_failure_with_error(
    response_id: Option<&str>,
    error: Value,
) -> NativeResponsesFrame {
    let failure = FailureCause::new(
        FailureSource::Proxy,
        error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let mut response = json!({"status": "failed", "error": error});
    if let Some(id) = response_id {
        response["id"] = json!(id);
    }
    let payload = json!({
        "type": "response.failed",
        "response": response,
    });
    NativeResponsesFrame::failure(payload).with_failure(failure)
}

pub(crate) struct NativeResponsesFrame {
    pub(crate) bytes: Bytes,
    pub(crate) payload: Option<Value>,
    pub(crate) collect_usage: bool,
    pub(crate) completed: bool,
    pub(in crate::proxy) failure: Option<FailureCause>,
    pub(in crate::proxy) failure_upstream_status: Option<u16>,
}

impl NativeResponsesFrame {
    fn new(bytes: Bytes, payload: Option<Value>, collect_usage: bool) -> Self {
        Self {
            bytes,
            payload,
            collect_usage,
            completed: false,
            failure: None,
            failure_upstream_status: None,
        }
    }

    fn unparsed(bytes: Bytes) -> Self {
        Self::new(bytes, None, false)
    }

    fn failure(payload: Value) -> Self {
        let bytes = Bytes::from(format!("event: response.failed\ndata: {payload}\n\n"));
        Self::new(bytes, Some(payload), true)
    }

    fn with_failure(mut self, failure: FailureCause) -> Self {
        self.failure = Some(failure);
        self
    }

    fn with_reconnect_failure(
        mut self,
        terminal: ReconnectTerminal,
        upstream_status: Option<u16>,
    ) -> Self {
        if let Some(status) = upstream_status {
            self.failure = Some(FailureCause::new(
                FailureSource::UpstreamHttp,
                terminal.code,
            ));
            self.failure_upstream_status = Some(status);
        }
        self
    }

    fn with_stream_status(mut self, status: Option<u16>) -> Self {
        self.failure_upstream_status = status;
        self
    }
}

/// Codex Desktop expects the full Responses usage shape. Some gateways send
/// only `input_tokens`/`output_tokens`/`total_tokens`, leaving cached and
/// reasoning sub-metrics blank. Fill only the missing detail keys on terminal
/// events so the client can format its token counts; never overwrite upstream
/// values and never touch non-terminal frames.
fn with_codex_usage_details(block: &Bytes, payload: Option<&Value>) -> (Bytes, Option<Value>) {
    let Some(value) = payload else {
        return (block.clone(), None);
    };
    if !matches!(
        value.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete")
    ) {
        return (block.clone(), Some(value.clone()));
    }
    let Some(original_usage) = value.get("usage").and_then(Value::as_object) else {
        return (block.clone(), Some(value.clone()));
    };
    let output_tokens = original_usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut usage = original_usage.clone();
    let mut changed = false;
    let input_details = usage
        .entry("input_tokens_details")
        .or_insert_with(|| json!({}));
    if input_details.get("cached_tokens").is_none() {
        input_details["cached_tokens"] = json!(0);
        changed = true;
    }
    let output_details = usage
        .entry("output_tokens_details")
        .or_insert_with(|| json!({}));
    if output_details.get("reasoning_tokens").is_none() {
        output_details["reasoning_tokens"] = json!(0);
        changed = true;
    }
    if output_details.get("text_tokens").is_none() {
        output_details["text_tokens"] = json!(output_tokens);
        changed = true;
    }
    if !changed {
        return (block.clone(), Some(value.clone()));
    }
    let mut event = value.clone();
    event["usage"] = Value::Object(usage);
    let text = String::from_utf8_lossy(block);
    let event_name = text
        .lines()
        .find_map(|line| line.strip_prefix("event: ").map(str::trim))
        .unwrap_or_else(|| {
            value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("response.completed")
        });
    let bytes = Bytes::from(format!("event: {event_name}\ndata: {event}\n\n"));
    (bytes, Some(event))
}

/// 原生 Codex Responses 的安全 SSE 重连。
///
/// 除上游错误终态兼容转换外保留协议字节。只有 `response.created` 和
/// SSE 注释已被发出时才允许传输重连。明确的容量拒绝还允许出现在已验证的空
/// `response.queued` / `response.in_progress` 之后；其它事件关闭两种重放路径。
#[allow(dead_code)]
pub fn create_resilient_responses_sse_stream(
    initial: ByteStream,
    reconnector: Option<StreamReconnector>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    create_resilient_responses_sse_stream_with_context(initial, reconnector, None, true)
}

/// 原生 Responses SSE 透传的可观测版本：在不记录正文的前提下，把中途
/// `response.failed`/`error` 事件写入 CCSM router log，并保留原有重连语义。
pub(crate) fn create_resilient_responses_sse_stream_with_context(
    initial: ByteStream,
    reconnector: Option<StreamReconnector>,
    log_context: Option<StreamLogContext>,
    capacity_retry_enabled: bool,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    create_resilient_responses_sse_frames(
        initial,
        None,
        reconnector,
        log_context,
        capacity_retry_enabled,
        false,
    )
    .map(|frame| frame.map(|frame| frame.bytes))
}

pub(crate) fn create_resilient_responses_sse_frames(
    initial: ByteStream,
    initial_upstream_status: Option<u16>,
    reconnector: Option<StreamReconnector>,
    log_context: Option<StreamLogContext>,
    capacity_retry_enabled: bool,
    track_usage: bool,
) -> impl Stream<Item = Result<NativeResponsesFrame, std::io::Error>> + Send {
    let mut stream_outcome = NativeStreamOutcomeGuard::new(log_context.as_ref());
    let window =
        (capacity_retry_enabled && reconnector.is_some()).then(CodexResponsesRetryWindow::new);
    let reconnector = reconnector.map(|reconnector| match &window {
        Some(window) => reconnector.with_codex_responses_retry_window(window.clone()),
        None => reconnector,
    });
    async_stream::stream! {
        if let Some(window) = &window {
            window.start();
        }
        stream_outcome.started = true;
        let mut retry_activity = StreamRetryActivityGuard::new(log_context.clone());
        let mut retry_attempt = 0;
        let mut retry_wait = ReconnectWaitState::default();
        let mut created_forwarded = false;
        let mut response_id: Option<String> = None;
        let mut semantic_output_forwarded = false;
        let mut capacity_replay_blocked = false;
        let mut capacity_retry_long_wait_mode = false;
        let mut evidence = NativeResponsesEvidence::default();
        let mut current = Some(initial);
        let mut current_upstream_status = initial_upstream_status;

        'attempts: loop {
            let Some(mut stream) = current.take() else { break };
            let mut frames = BoundedSseFrames::default();
            let mut upstream_idle = UpstreamSseIdle::new(reconnector.as_ref());
            let mut established = retry_attempt > 0;

            let mut retrying_capacity = false;
            let mut capacity_terminal = None;
            let mut transport_failure = None;
            let mut reason = 'stream: loop {
                let item = match upstream_idle.read(&mut stream, established).await {
                    UpstreamRead::Item(item) => item,
                    UpstreamRead::Keepalive => {
                        yield Ok(NativeResponsesFrame::unparsed(Bytes::from_static(STREAM_KEEPALIVE_COMMENT)));
                        continue;
                    }
                };

                let Some(item) = item else {
                    let pending = frames.take_pending();
                    if !pending.is_empty() {
                        // 不能验证残块是否只是脚手架；原样发出并关闭重放通道。
                        semantic_output_forwarded = true;
                        yield Ok(NativeResponsesFrame::unparsed(pending));
                    }
                    if semantic_output_forwarded {
                        let message = "Upstream Responses SSE ended without a terminal event after semantic output";
                        log::error!("[Codex/Responses] {message}");
                        retry_activity.finish();
                        stream_outcome.finish(NativeStreamOutcome::ProtocolError);
                        yield Ok(native_responses_failed_terminal_sse(
                            response_id.as_deref(),
                            "upstream_terminal_event_missing",
                            message,
                        ).with_stream_status(current_upstream_status));
                        break 'attempts;
                    }
                    break 'stream "upstream Responses SSE ended before semantic output".into();
                };

                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let chain = crate::proxy::error::error_chain_message(&error);
                        let failure = FailureCause::transport_chain(&chain);
                        if semantic_output_forwarded || !frames.take_pending().is_empty() {
                            let message = native_responses_transport_error_message(&error);
                            log::error!(
                                "[Codex/Responses] upstream stream failed with delivered output or an incomplete event: {chain}; client_message={message}",
                            );
                            retry_activity.finish();
                            stream_outcome.finish(NativeStreamOutcome::Unknown);
                            yield Ok(native_responses_failed_terminal_sse(
                                response_id.as_deref(),
                                "stream_error",
                                message,
                            ).with_failure(failure).with_stream_status(current_upstream_status));
                            break 'attempts;
                        }
                        transport_failure = Some(failure);
                        break 'stream format!("upstream Responses SSE transport error: {error}");
                    }
                };
                let mut input = chunk.as_ref();
                while let Some(frame) = frames.read(&mut input) {
                    let SseFrame::Complete(block) = frame else {
                        retry_activity.finish();
                        stream_outcome.finish(NativeStreamOutcome::ProtocolError);
                        yield Ok(ReconnectTerminal::new("upstream_sse_frame_too_large")
                            .native_frame(response_id.as_deref())
                            .with_stream_status(current_upstream_status));
                        break 'attempts;
                    };
                    let (event_name, payload, collect_usage) =
                        inspect_raw_responses_sse_block(&block, track_usage);
                    let terminal_disposition =
                        if let (Some(event_name), Some(payload)) =
                            (event_name.as_deref(), payload.as_ref())
                        {
                            evidence.observe_event(event_name, payload);
                            classify_native_responses_terminal(event_name, payload, evidence)
                        } else {
                            None
                        };
                    // A header alone cannot confer replay eligibility. Codex
                    // dispatches by payload type, so malformed or mismatched
                    // created blocks may already have entered its output state.
                    let verified_created = payload.as_ref().is_some_and(|payload| {
                        payload.get("response").is_some_and(Value::is_object)
                            && payload.get("type").is_none_or(|kind| {
                                kind.as_str() == Some("response.created")
                            })
                    });
                    match (event_name.as_deref(), terminal_disposition) {
                        (Some("response.created"), _) if verified_created && created_forwarded => {
                            // 新连接会再次宣告 response.created；客户端已经见过它。
                        }
                        (Some("response.created"), _) if verified_created => {
                            established = true;
                            created_forwarded = true;
                            response_id = payload.as_ref().and_then(|value| value.pointer("/response/id")).and_then(Value::as_str).map(str::to_string);
                            if let Some(window) = &window {
                                window.note_event();
                            }
                            yield Ok(NativeResponsesFrame::new(block, payload, collect_usage));
                        }
                        (None, _) if raw_sse_block_is_comment(&block) => {
                            established = true;
                            yield Ok(NativeResponsesFrame::unparsed(block));
                        }
                        (Some(_), Some(disposition)) => {
                            if let Some(context) = log_context.as_ref() {
                                log_native_responses_sse_error(
                                    context,
                                    &block,
                                    payload.as_ref(),
                                    retry_attempt,
                                );
                            }
                            match disposition {
                                NativeResponsesTerminalDisposition::Completed => {
                                    retry_activity.finish();
                                    stream_outcome.finish(NativeStreamOutcome::Completed);
                                    if let Some(admission) =
                                        admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                                    {
                                        admission.note_stream_completed().await;
                                    }
                                    let (frame_bytes, frame_payload) =
                                        with_codex_usage_details(&block, payload.as_ref());
                                    let mut frame = NativeResponsesFrame::new(
                                        frame_bytes,
                                        frame_payload,
                                        collect_usage,
                                    );
                                    frame.completed = frame.payload.as_ref().is_some_and(|payload| {
                                        payload.get("type").is_none_or(|kind| {
                                            kind.as_str() == Some("response.completed")
                                        })
                                    });
                                    yield Ok(frame);
                                }
                                NativeResponsesTerminalDisposition::Incomplete => {
                                    retry_activity.finish();
                                    stream_outcome.finish(NativeStreamOutcome::Incomplete);
                                    let (frame_bytes, frame_payload) =
                                        with_codex_usage_details(&block, payload.as_ref());
                                    yield Ok(NativeResponsesFrame::new(
                                        frame_bytes,
                                        frame_payload,
                                        collect_usage,
                                    ));
                                }
                                NativeResponsesTerminalDisposition::Failed => {
                                    let capacity_failure = payload.as_ref().is_some_and(|payload| {
                                        is_capacity_error_payload(payload, None)
                                    });
                                    if let Some(payload) = payload.as_ref().filter(|payload| {
                                        capacity_failure && error_conflicts_with_lifecycle(payload)
                                    }) {
                                        retry_activity.finish();
                                        stream_outcome.finish(NativeStreamOutcome::Unknown);
                                        yield Ok(native_responses_failure_with_metadata(
                                            payload,
                                            response_id.as_deref(),
                                            ReconnectTerminal::new("response_pending").error(),
                                        ).with_failure(FailureCause::new(FailureSource::Proxy, "response_pending"))
                                            .with_stream_status(current_upstream_status));
                                        break 'attempts;
                                    }
                                    let gateway_pressure_code = payload
                                        .as_ref()
                                        .and_then(gateway_capacity_pressure_payload_code);
                                    if gateway_pressure_code.is_some() {
                                        if let Some(admission) =
                                            admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                                        {
                                            admission.note_provider_capacity_limit().await;
                                        }
                                    }
                                    let long_wait = capacity_retry_long_wait_mode
                                        || (capacity_failure && payload.as_ref().is_some_and(capacity_error_requires_long_wait));
                                    let deadline_allows_retry = reconnector.as_ref().is_none_or(|reconnector| {
                                        !capacity_failure || retry_wait.plan_delay(
                                            retry_attempt.saturating_add(1),
                                            long_wait,
                                            reconnector.unlimited(),
                                            reconnector.capacity_dispatch_deadline(),
                                            Some(reconnector.capacity_retry_max_wait),
                                        ).is_some()
                                    });
                                    if let Some(context) = log_context.as_ref() {
                                        let reason = match reconnector.as_ref() {
                                            _ if !capacity_retry_enabled => "retry_disabled",
                                            _ if capacity_replay_blocked => "semantic_output_forwarded",
                                            _ if !capacity_failure => "not_capacity",
                                            _ if gateway_pressure_code.is_some() => {
                                                gateway_pressure_code.unwrap_or("gateway_concurrency_limit")
                                            }
                                            None => "reconnector_unavailable",
                                            Some(reconnector) if reconnector.exhausted(retry_attempt, &retry_wait, long_wait) => "budget_exhausted",
                                            Some(_) if !deadline_allows_retry => CODEX_RESPONSES_CAPACITY_DEADLINE,
                                            Some(_) => "retry_started",
                                        };
                                        let event_class = match event_name.as_deref() {
                                            Some("error" | "response.error") => "generic_error",
                                            Some("response.failed") => "response_failed",
                                            _ => "other_terminal",
                                        };
                                        append_stream_diagnostic(
                                            "capacity_retry_decision",
                                            &[
                                                ("stage", "native_responses".to_string()),
                                                ("trace", context.request_trace.clone()),
                                                ("session", context.session_id.clone()),
                                                ("model", context.model.clone()),
                                                ("provider", context.provider_id.clone()),
                                                ("reason", reason.to_string()),
                                                ("capacity", capacity_failure.to_string()),
                                                ("enabled", capacity_retry_enabled.to_string()),
                                                ("semantic", capacity_replay_blocked.to_string()),
                                                ("reconnector", reconnector.is_some().to_string()),
                                                ("attempt", retry_attempt.to_string()),
                                                ("event_class", event_class.to_string()),
                                            ],
                                        );
                                    }
                                    if capacity_retry_enabled
                                        && !capacity_replay_blocked
                                        && capacity_failure
                                        && gateway_pressure_code.is_none()
                                        && deadline_allows_retry
                                        && reconnector.is_some()
                                    {
                                        capacity_retry_long_wait_mode = long_wait;
                                        retrying_capacity = true;
                                        capacity_terminal = Some((block, payload, collect_usage, event_name));
                                        break 'stream "upstream reported model capacity pressure".into();
                                    }
                                    retry_activity.finish();
                                    stream_outcome.finish(NativeStreamOutcome::UpstreamFailed);
                                    yield Ok(normalize_native_responses_failure(
                                        NativeResponsesFrame::new(block, payload, collect_usage),
                                        event_name.as_deref(),
                                        response_id.as_deref(),
                                    ).with_stream_status(current_upstream_status));
                                }
                                NativeResponsesTerminalDisposition::ProtocolError {
                                    code,
                                    message,
                                } => {
                                    log::error!(
                                        "[Codex/Responses] rejected invalid terminal event: code={code}; {message}"
                                    );
                                    // Fix the invalid lifecycle without erasing an authoritative
                                    // pending, cancellation, or retry veto in the original frame.
                                    let mut error = json!({"code": code, "message": message});
                                    if let (Some(event), Some(payload)) =
                                        (event_name.as_deref(), payload.as_ref())
                                    {
                                        error = preserve_responses_terminal_error(event, payload, error);
                                        // A positive retry flag is not evidence that an invalid
                                        // terminal frame is replayable. Keep the ordinary fallback.
                                        if let Some(fields) = error.as_object_mut().filter(|fields| {
                                            fields.get("retryable") == Some(&Value::Bool(true))
                                        }) {
                                            fields.remove("retryable");
                                        }
                                    }
                                    retry_activity.finish();
                                    stream_outcome.finish(match error.get("code").and_then(Value::as_str) {
                                        Some("response_pending") => NativeStreamOutcome::Unknown,
                                        Some("cancelled") => NativeStreamOutcome::Cancelled,
                                        _ => NativeStreamOutcome::ProtocolError,
                                    });
                                    yield Ok(native_responses_failure_with_error(response_id.as_deref(), error)
                                        .with_stream_status(current_upstream_status));
                                }
                            }
                            break 'attempts;
                        }
                        _ => {
                            // Explicit capacity rejection can be replayed after validated
                            // empty progress. An ambiguous transport failure still cannot.
                            let empty_progress = native_responses_empty_progress(
                                event_name.as_deref(),
                                payload.as_ref(),
                            );
                            if empty_progress {
                                if let Some(window) = &window {
                                    window.note_event();
                                }
                            }
                            capacity_replay_blocked |= !empty_progress;
                            established = true;
                            semantic_output_forwarded = true;
                            yield Ok(NativeResponsesFrame::new(block, payload, collect_usage));
                        }
                    }
                }
            };

            drop(stream);
            let mut reconnect_http_status = None;
            loop {
                let Some(reconnector) = reconnector.as_ref() else {
                    let message = if semantic_output_forwarded {
                        "Upstream Responses SSE ended without a terminal event after semantic output"
                    } else {
                        "Upstream Responses SSE ended without a terminal event"
                    };
                    log::error!("[Codex/Responses] {message}: {reason}");
                    retry_activity.finish();
                    stream_outcome.finish(NativeStreamOutcome::ProtocolError);
                    let mut terminal = native_responses_failed_terminal_sse(
                        response_id.as_deref(),
                        "upstream_terminal_event_missing",
                        message,
                    );
                    if let Some(failure) = transport_failure {
                        terminal = terminal.with_failure(failure);
                    }
                    yield Ok(terminal.with_stream_status(current_upstream_status));
                    break 'attempts;
                };
                let retry_limit = reconnector.retry_limit();
                if reconnector.exhausted(retry_attempt, &retry_wait, capacity_retry_long_wait_mode) {
                    let message = if retrying_capacity {
                        "上游模型持续处于容量压力，自动续跑次数已耗尽，请稍后重试"
                    } else {
                        "上游响应流在输出正文前反复中断，自动重连已耗尽，请检查网络或代理后重试"
                    };
                    retry_activity.emit(
                        "native_responses",
                        "retries_exhausted",
                        retry_attempt,
                        retry_limit,
                        Some(if retrying_capacity {
                            "capacity_retry_exhausted"
                        } else {
                            "transport_retry_exhausted"
                        }),
                    );
                    log::error!(
                        "[Codex/Responses] stream failed after {retry_attempt} reconnect attempt(s): {reason}; client_message={message}"
                    );
                    retry_activity.finish();
                    stream_outcome.finish(NativeStreamOutcome::RetryExhausted);
                    let mut terminal = native_responses_failed_terminal_sse(
                        response_id.as_deref(),
                        if retrying_capacity { "capacity_retry_exhausted" } else { "stream_error" },
                        message,
                    );
                    if let Some(failure) = transport_failure.filter(|_| !retrying_capacity) {
                        terminal = terminal.with_failure(failure);
                    }
                    if let Some(status) = reconnect_http_status {
                        let code = if retrying_capacity { "capacity_retry_exhausted" } else { "" };
                        terminal = terminal.with_failure(FailureCause::new(FailureSource::UpstreamHttp, code))
                            .with_stream_status(Some(status));
                    } else if retry_attempt == 0 {
                        terminal = terminal.with_stream_status(current_upstream_status);
                    }
                    yield Ok(terminal);
                    break 'attempts;
                }
                retry_attempt = retry_attempt.saturating_add(1);
                stream_outcome.attempt = retry_attempt;
                if retrying_capacity {
                    log::warn!(
                        "[Codex/Responses] upstream capacity pressure before semantic output; reconnecting (attempt {retry_attempt}/{retry_limit})"
                    );
                } else {
                    log::warn!(
                        "[Codex/Responses] upstream stream dropped before semantic output ({reason}); reconnecting (attempt {retry_attempt}/{retry_limit})"
                    );
                }
                retry_activity.emit(
                    "native_responses",
                    "retry_scheduled",
                    retry_attempt,
                    retry_limit,
                    Some(if retrying_capacity {
                        "capacity_pressure"
                    } else {
                        "stream_interrupted"
                    }),
                );
                let connect_result = {
                    let progress = reconnector.connect_with_keepalives(
                        &mut retry_wait,
                        &mut retry_activity,
                        ReconnectStage::NativeResponses,
                        retry_attempt,
                        retrying_capacity && capacity_retry_long_wait_mode,
                        retrying_capacity,
                    );
                    futures::pin_mut!(progress);
                    loop {
                        match progress.next().await.expect("reconnect attempt reports its result") {
                            ReconnectProgress::Heartbeat => yield Ok(NativeResponsesFrame::unparsed(Bytes::from_static(STREAM_KEEPALIVE_COMMENT))),
                            ReconnectProgress::Finished(result) => break result,
                        }
                    }
                };
                match connect_result {
                    Ok((stream, status)) => {
                        current_upstream_status = Some(status);
                        current = Some(stream);
                        continue 'attempts;
                    }
                    Err(failure) => {
                        if failure.reason_class == CODEX_RESPONSES_CAPACITY_DEADLINE {
                            retry_activity.finish();
                            stream_outcome.finish(NativeStreamOutcome::UpstreamFailed);
                            if let Some((block, payload, collect_usage, event_name)) = capacity_terminal {
                                yield Ok(normalize_native_responses_failure(
                                    NativeResponsesFrame::new(block, payload, collect_usage),
                                    event_name.as_deref(),
                                    response_id.as_deref(),
                                ).with_stream_status(current_upstream_status));
                            } else {
                                yield Ok(ReconnectTerminal::capacity_wait_exceeded().native_frame(response_id.as_deref()));
                            }
                            break 'attempts;
                        }
                        reconnect_http_status = failure.upstream_status;
                        reason = failure.reason.clone();
                        if let Some(terminal) = failure.terminal {
                            retry_activity.finish();
                            stream_outcome.finish(if terminal.code == "response_pending" {
                                NativeStreamOutcome::Unknown
                            } else {
                                NativeStreamOutcome::UpstreamFailed
                            });
                            yield Ok(terminal.native_frame(response_id.as_deref())
                                .with_reconnect_failure(terminal, failure.upstream_status));
                            break 'attempts;
                        }
                        if retrying_capacity && !failure.capacity_retryable {
                            let terminal = ReconnectTerminal::new("capacity_retry_stopped");
                            log::warn!(
                                "[Codex/Responses] {}: {reason}; client_message=capacity_retry_stopped",
                                terminal.message,
                            );
                            retry_activity.finish();
                            stream_outcome.finish(NativeStreamOutcome::UpstreamFailed);
                            yield Ok(terminal.native_frame(response_id.as_deref())
                                .with_reconnect_failure(terminal, failure.upstream_status));
                            break 'attempts;
                        }
                        retrying_capacity |= failure.confirms_capacity();
                    }
                }
            }
        }
        retry_activity.finish();
        stream_outcome.finish(NativeStreamOutcome::Unknown);
    }
}

/// Chat Completions SSE 的安全重连。
///
/// OpenCode/OpenAI-compatible 上游通常不提供 Responses SSE，而是返回
/// Chat Completions SSE。该包装器在尚未向下游转发任何实质 Chat 内容前，
/// 允许重新执行同一上游请求；role-only 首块视为协议脚手架，重连后只保留一次。
pub(crate) fn create_resilient_chat_sse_stream_with_context(
    initial: ByteStream,
    reconnector: Option<StreamReconnector>,
    log_context: Option<StreamLogContext>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut retry_activity = StreamRetryActivityGuard::new(log_context.clone());
        let mut attempt = 0;
        let mut retry_wait = ReconnectWaitState::default();
        let mut current = Some(initial);
        let mut scaffold_forwarded = false;
        let mut semantic_output_forwarded = false;
        let mut capacity_long_wait_mode = false;

        'attempts: loop {
            let Some(mut stream) = current.take() else { break };
            let mut frames = BoundedSseFrames::default();
            let mut upstream_idle = UpstreamSseIdle::new(reconnector.as_ref());
            let mut established = attempt > 0;
            let mut failure: Option<(String, String)> = None;
            let mut capacity_block = None;
            let mut terminal = false;

            loop {
                let item = match upstream_idle.read(&mut stream, established).await {
                    UpstreamRead::Item(item) => item,
                    UpstreamRead::Keepalive => {
                        yield Ok(Bytes::from_static(STREAM_KEEPALIVE_COMMENT));
                        continue;
                    }
                };

                let Some(item) = item else {
                    let pending = frames.take_pending();
                    if !pending.is_empty() {
                        semantic_output_forwarded = true;
                        yield Ok(pending);
                        failure = Some((
                            "residual_before_terminal".to_string(),
                            "upstream Chat Completions SSE ended with an unparsed residual block".to_string(),
                        ));
                    } else if !terminal && !semantic_output_forwarded {
                        failure = Some((
                            "premature_eof".to_string(),
                            "upstream Chat Completions SSE ended before semantic output".to_string(),
                        ));
                    }
                    break;
                };

                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        if semantic_output_forwarded || !frames.take_pending().is_empty() {
                            let message = native_responses_transport_error_message(&error);
                            log::error!(
                                "[Chat/Completions] upstream stream failed with delivered output or an incomplete event: {}; client_message={message}",
                                crate::proxy::error::error_chain_message(&error)
                            );
                            if let Some(context) = log_context.as_ref() {
                                log_chat_stream_drop(
                                    context,
                                    if semantic_output_forwarded { "transport_error_after_semantic_output" } else { "residual_before_terminal" },
                                    &crate::proxy::error::error_chain_message(&error),
                                    attempt,
                                );
                            }
                            retry_activity.finish();
                            yield Ok(chat_transport_error_sse(message));
                            terminal = true;
                        } else {
                            failure = Some((
                                "transport_error".to_string(),
                                format!("upstream Chat Completions SSE transport error: {error}"),
                            ));
                        }
                        break;
                    }
                };
                let mut input = chunk.as_ref();
                while let Some(frame) = frames.read(&mut input) {
                    let SseFrame::Complete(block) = frame else {
                        retry_activity.finish();
                        yield Ok(ReconnectTerminal::new("upstream_sse_frame_too_large").chat());
                        break 'attempts;
                    };
                    let mut payload = None;
                    match classify_chat_sse_block(&block, &mut payload) {
                        ChatSseBlockDisposition::Ignore => {}
                        ChatSseBlockDisposition::Comment => {
                            established = true;
                            yield Ok(block);
                        }
                        ChatSseBlockDisposition::Done => {
                            terminal = true;
                            retry_activity.finish();
                            if let Some(admission) =
                                admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                            {
                                admission.note_stream_completed().await;
                            }
                            yield Ok(block);
                            break;
                        }
                        ChatSseBlockDisposition::Error => {
                            if let Some(context) = log_context.as_ref() {
                                log_chat_upstream_error(context, &block, payload.as_ref(), attempt);
                            }
                            let gateway_capacity_pressure = payload
                                .as_ref()
                                .is_some_and(is_gateway_capacity_pressure_payload);
                            if gateway_capacity_pressure {
                                if let Some(admission) =
                                    admission_for_stream(reconnector.as_ref(), log_context.as_ref())
                                {
                                    admission.note_provider_capacity_limit().await;
                                }
                            }
                            if !gateway_capacity_pressure
                                && !semantic_output_forwarded
                                && reconnector.as_ref().is_some_and(|reconnector| {
                                    reconnector.capacity_retry_enabled && reconnector.retry_limit() > 0
                                })
                                && payload.as_ref().is_some_and(|payload| {
                                    !error_conflicts_with_lifecycle(payload)
                                        && is_capacity_error_payload(payload, None)
                                })
                            {
                                let reason_class = if payload
                                    .as_ref()
                                    .is_some_and(capacity_error_requires_long_wait)
                                {
                                    capacity_long_wait_mode = true;
                                    "capacity_error_long_wait"
                                } else {
                                    "capacity_error"
                                };
                                failure = Some((
                                    reason_class.to_string(),
                                    "upstream Chat SSE reported temporary capacity exhaustion".to_string(),
                                ));
                                capacity_block = Some(block);
                                break;
                            }
                            semantic_output_forwarded = true;
                            terminal = true;
                            retry_activity.finish();
                            yield Ok(block);
                            break;
                        }
                        ChatSseBlockDisposition::Scaffold => {
                            // role-only chunk 只用于建立流生命周期；重连后的重复首块必须抑制。
                            if !scaffold_forwarded {
                                established = true;
                                scaffold_forwarded = true;
                                yield Ok(block);
                            }
                        }
                        ChatSseBlockDisposition::Semantic => {
                            established = true;
                            semantic_output_forwarded = true;
                            yield Ok(block);
                        }
                    }
                }

                if failure.is_some() || terminal {
                    break;
                }
            }

            if terminal {
                break 'attempts;
            }

            if let Some((mut reason_class, reason)) = failure {
                drop(stream);
                if semantic_output_forwarded {
                    let message = "上游 Chat Completions 响应流在输出正文后中断，无法安全自动重放";
                    log::error!("[Chat/Completions] {message}: {reason}");
                    if let Some(context) = log_context.as_ref() {
                        log_chat_stream_drop(
                            context,
                            "dropped_after_semantic_output",
                            &reason,
                            attempt,
                        );
                    }
                    retry_activity.finish();
                    yield Ok(chat_transport_error_sse(message));
                    break 'attempts;
                }

                let Some(reconnector) = reconnector.as_ref() else {
                    let message = "上游 Chat Completions 响应流在输出正文前中断";
                    log::error!("[Chat/Completions] stream dropped without reconnector ({reason})");
                    if let Some(context) = log_context.as_ref() {
                        log_chat_stream_drop(context, &reason_class, &reason, attempt);
                    }
                    retry_activity.finish();
                    yield Ok(chat_transport_error_sse(message));
                    break 'attempts;
                };

                let mut reason = reason;
                let mut capacity_retry = reason_class.starts_with("capacity_error");
                loop {
                    let effective_max_retries = reconnector.retry_limit();
                    if reconnector.exhausted(attempt, &retry_wait, capacity_long_wait_mode) {
                        let message = if capacity_retry {
                            "上游 Chat Completions 持续处于容量压力，自动重连已耗尽，请稍后重试"
                        } else {
                            "上游 Chat Completions 响应流反复中断，自动重连已耗尽，请检查网络或代理后重试"
                        };
                        log::error!(
                            "[Chat/Completions] stream failed after {attempt} reconnect attempt(s): {reason}"
                        );
                        retry_activity.emit(
                            "chat_completions",
                            "retries_exhausted",
                            attempt,
                            effective_max_retries,
                            Some(reason_class.as_str()),
                        );
                        if let Some(context) = log_context.as_ref() {
                            log_chat_stream_drop(context, "retries_exhausted", &reason, attempt);
                        }
                        retry_activity.finish();
                        if let Some(block) = capacity_block.filter(|_| reconnector.codex_chat_bridge) {
                            yield Ok(block);
                        } else {
                            yield Ok(chat_retries_exhausted_error_sse(message));
                        }
                        break 'attempts;
                    }

                    attempt = attempt.saturating_add(1);
                    retry_activity.emit(
                        "chat_completions",
                        "retry_scheduled",
                        attempt,
                        effective_max_retries,
                        Some(reason_class.as_str()),
                    );
                    if effective_max_retries == u32::MAX {
                        log::warn!(
                            "[Chat/Completions] upstream stream dropped before semantic output ({reason}); reconnecting (relentless attempt {attempt})"
                        );
                    } else {
                        log::warn!(
                            "[Chat/Completions] upstream stream dropped before semantic output ({reason}); reconnecting (attempt {attempt}/{effective_max_retries})"
                        );
                    }
                    if let Some(context) = log_context.as_ref() {
                        log_chat_stream_drop(context, "retry_scheduled", &reason, attempt);
                    }
                    let connect_result = {
                        let progress = reconnector.connect_with_keepalives(
                            &mut retry_wait,
                            &mut retry_activity,
                            reconnector.chat_reconnect_stage(),
                            attempt,
                            capacity_retry && capacity_long_wait_mode,
                            capacity_retry,
                        );
                        futures::pin_mut!(progress);
                        loop {
                            match progress.next().await.expect("reconnect attempt reports its result") {
                                ReconnectProgress::Heartbeat => yield Ok(Bytes::from_static(STREAM_KEEPALIVE_COMMENT)),
                                ReconnectProgress::Finished(result) => break result,
                            }
                        }
                    };
                    match connect_result {
                        Ok((stream, _)) => {
                            current = Some(stream);
                            continue 'attempts;
                        }
                        Err(failure) => {
                            reason = failure.reason.clone();
                            reason_class = failure.reason_class.into();
                            if let Some(terminal) = failure.terminal {
                                retry_activity.finish();
                                yield Ok(terminal.chat());
                                break 'attempts;
                            }
                            if failure.reason_class == CODEX_RESPONSES_CAPACITY_DEADLINE {
                                retry_activity.finish();
                                if let Some(block) = capacity_block {
                                    yield Ok(block);
                                } else {
                                    yield Ok(ReconnectTerminal::capacity_wait_exceeded().chat());
                                }
                                break 'attempts;
                            }
                            if capacity_retry && !failure.capacity_retryable {
                                retry_activity.finish();
                                yield Ok(ReconnectTerminal::new("capacity_retry_stopped").chat());
                                break 'attempts;
                            }
                            capacity_retry |= failure.confirms_capacity();
                        }
                    }
                }
            }
        }
        retry_activity.finish();
    }
}

enum ChatSseBlockDisposition {
    Ignore,
    Comment,
    Scaffold,
    Semantic,
    Done,
    Error,
}

/// 按 OpenAI Chat Completions 语义保守分类一个完整 SSE block。
fn classify_chat_sse_block(
    block: &[u8],
    error_payload: &mut Option<Value>,
) -> ChatSseBlockDisposition {
    let text = match std::str::from_utf8(block) {
        Ok(text) => text,
        Err(_) => return ChatSseBlockDisposition::Semantic,
    };
    if raw_sse_block_is_comment(block) {
        return ChatSseBlockDisposition::Comment;
    }

    let mut event_name = None;
    let mut data_lines = Vec::new();
    for line in text.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            event_name = Some(event.trim());
        } else if let Some(data) = strip_sse_field(line, "data") {
            data_lines.push(data);
        }
    }

    let Some(data) = data_lines.first() else {
        return ChatSseBlockDisposition::Ignore;
    };
    let joined = data_lines.join("\n");
    let _ = data;
    if joined.trim() == "[DONE]" {
        return ChatSseBlockDisposition::Done;
    }

    let value = match parse_raw_responses_sse_payload(&joined) {
        Some(value) => value,
        None => return ChatSseBlockDisposition::Semantic,
    };
    if event_name == Some("error") || value.get("error").is_some_and(|e| !e.is_null()) {
        *error_payload = Some(value);
        return ChatSseBlockDisposition::Error;
    }

    if chat_payload_is_scaffold(&value) {
        ChatSseBlockDisposition::Scaffold
    } else {
        ChatSseBlockDisposition::Semantic
    }
}

pub(crate) fn chat_payload_is_scaffold(value: &Value) -> bool {
    let has_semantic_choice =
        value
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    let finish_reason = choice.get("finish_reason").is_some_and(|v| !v.is_null());
                    let delta_semantic = choice.get("delta").is_some_and(|delta| {
                        delta.as_object().is_some_and(|delta| {
                            delta.iter().any(|(key, value)| match value {
                                Value::Null => false,
                                Value::String(text) => key != "role" && !text.is_empty(),
                                _ => key != "role",
                            })
                        })
                    });
                    let message_semantic = choice.get("message").is_some_and(|message| {
                        message.as_object().is_some_and(|message| {
                            message.iter().any(|(key, value)| match value {
                                Value::Null => false,
                                Value::String(text) => key != "role" && !text.is_empty(),
                                _ => key != "role",
                            })
                        })
                    });
                    finish_reason || delta_semantic || message_semantic
                })
            });
    if has_semantic_choice {
        return false;
    }

    let known_scaffold_keys = [
        "id",
        "object",
        "created",
        "model",
        "choices",
        "system_fingerprint",
        "service_tier",
    ];
    let unknown_top_level = value.as_object().is_some_and(|object| {
        object
            .keys()
            .any(|key| !known_scaffold_keys.contains(&key.as_str()))
    });
    !unknown_top_level
}

fn chat_transport_error_sse(message: &str) -> Bytes {
    chat_stream_error_sse(message, "ccswitch_chat_stream_interrupted")
}

fn chat_retries_exhausted_error_sse(message: &str) -> Bytes {
    chat_stream_error_sse(message, "ccswitch_chat_stream_retries_exhausted")
}

fn chat_stream_error_sse(message: &str, code: &'static str) -> Bytes {
    let payload = json!({
        "error": {
            "type": "stream_error",
            "code": code,
            "retryable": true,
            "message": message,
        }
    });
    // OpenAI-compatible clients use the DONE sentinel to close their SSE
    // parser even when the final data event is an error.
    Bytes::from(format!("event: error\ndata: {payload}\n\ndata: [DONE]\n\n"))
}

fn chat_drop_message_hash(reason: &str) -> String {
    let digest = Sha256::digest(reason.as_bytes());
    hex::encode(digest)[..16].to_string()
}

fn log_chat_stream_drop(
    context: &StreamLogContext,
    reason_class: &str,
    reason: &str,
    attempt: u32,
) {
    crate::proxy::codex_router_log::append_event(
        "upstream_sse_drop",
        &[
            ("stage", "chat_completions".to_string()),
            ("session", context.session_id.clone()),
            ("model", context.model.clone()),
            ("provider", context.provider_id.clone()),
            ("reason_class", reason_class.to_string()),
            ("message_hash", chat_drop_message_hash(reason)),
            ("attempt", attempt.to_string()),
        ],
    );
}

fn log_chat_upstream_error(
    context: &StreamLogContext,
    block: &[u8],
    payload: Option<&Value>,
    attempt: u32,
) {
    if let Some(diagnostic) = native_responses_sse_error_diagnostic(block, payload) {
        append_stream_diagnostic(
            "upstream_sse_error",
            &[
                ("stage", "chat_completions".to_string()),
                ("trace", context.request_trace.clone()),
                ("session", context.session_id.clone()),
                ("model", context.model.clone()),
                ("provider", context.provider_id.clone()),
                ("sse_event", diagnostic.event_name),
                ("error_type", diagnostic.error_type),
                ("message_class", diagnostic.message_class.to_string()),
                ("message_hash", diagnostic.message_hash),
                ("attempt", attempt.to_string()),
            ],
        );
    }
}

/// 单个转换器输出块里解析出的 Anthropic SSE 事件。
struct ScannedEvent {
    name: &'static str,
    data: Option<Value>,
    /// 事件在原始块文本中的完整片段（含结尾空行），用于选择性转发。
    raw: String,
}

/// 转换器产出的块都是本进程自己构造的 `event: X\ndata: {...}\n\n` 文本；
/// 这里做一次浅解析以便分类。解析失败的片段按"实质内容"保守处理。
fn scan_chunk(chunk: &str) -> Vec<ScannedEvent> {
    let mut blocks = SseBlocks::new(chunk);
    let mut events = Vec::new();
    for block in blocks.by_ref() {
        if block.trim().is_empty() {
            continue;
        }
        let mut name = "";
        let mut data_lines: Vec<&str> = Vec::new();
        for line in block.lines() {
            if let Some(event) = strip_sse_field(line, "event") {
                name = event.trim();
            } else if let Some(data) = strip_sse_field(line, "data") {
                data_lines.push(data);
            }
        }
        let data = serde_json::from_str::<Value>(&data_lines.join("\n")).ok();
        let name = if name.is_empty() {
            data.as_ref()
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("")
        } else {
            name
        };
        // 分类只关心这四种身份，映射为静态名以避免借用局部 buffer。
        let name_owned: &'static str = match name {
            "message_start" => "message_start",
            "message_stop" => "message_stop",
            "ping" => "ping",
            "error" => "error",
            _ => "",
        };
        events.push(ScannedEvent {
            name: name_owned,
            data,
            raw: format!("{block}\n\n"),
        });
    }
    // 转换器只产出完整块；万一出现残块，按实质内容原样转发，绝不吞字节。
    if !blocks.remaining().is_empty() {
        events.push(ScannedEvent {
            name: "",
            data: None,
            raw: blocks.remaining().to_owned(),
        });
    }
    events
}

/// 只把携带 [`RETRYABLE_STREAM_MARKER`] 注释行的错误事件视为可重试。
///
/// 该标记仅由本进程的转换器在传输层中断（`stream_error`）与无终止事件的
/// 过早 EOF（`stream_truncated`）时附加。不能改判 `error.type`：上游语义性
/// 失败的 type 逐字透传自上游可控字段，恰好叫 "stream_error" 时会被误吸收。
fn is_retryable_error_event(event: &ScannedEvent) -> bool {
    event.name == "error"
        && event
            .raw
            .lines()
            .any(|line| line == RETRYABLE_STREAM_MARKER)
}

fn retry_failure_reason(event: &ScannedEvent) -> String {
    event
        .data
        .as_ref()
        .and_then(|data| data.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or("Responses upstream stream failed")
        .to_string()
}

/// 把 Responses 上游字节流转换为 Anthropic SSE，并在下游只收到协议脚手架
/// （`message_start`/`ping`）时对可重试的流中断做有界自动重连。
///
/// 无论是否带 `reconnector`，`message_start` 之后上游每静默
/// [`KEEPALIVE_INTERVAL`] 就向下游发一次 ping（推理模型隐藏思考期间上游可
/// 整段无事件），至多持续 [`UPSTREAM_SILENCE_KEEPALIVE_LIMIT`]。除此之外，
/// `reconnector` 为 `None` 时行为与 `create_anthropic_sse_stream_from_responses`
/// 完全一致。
pub(crate) fn create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context(
    initial: ByteStream,
    reconnector: Option<StreamReconnector>,
    hosted_web_search_name: Option<String>,
    max_web_search_uses: Option<u64>,
    log_context: Option<StreamLogContext>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut retry_activity = StreamRetryActivityGuard::new(log_context.clone());
        let Some(reconnector) = reconnector else {
            // 无重连工厂：不做重试，但思考期心跳与主循环保持同款语义。
            let translated = create_anthropic_sse_stream_from_responses_with_web_search_options(
                initial,
                hosted_web_search_name.clone(),
                max_web_search_uses,
            );
            futures::pin_mut!(translated);
            let mut message_start_forwarded = false;
            loop {
                let mut silent = Duration::ZERO;
                let next = loop {
                    match tokio::time::timeout(KEEPALIVE_INTERVAL, translated.next()).await {
                        Ok(item) => break item,
                        Err(_) => {
                            silent += KEEPALIVE_INTERVAL;
                            if message_start_forwarded
                                && silent <= UPSTREAM_SILENCE_KEEPALIVE_LIMIT
                            {
                                yield Ok(anthropic_sse("ping", &json!({"type": "ping"})));
                            }
                        }
                    }
                };
                let Some(item) = next else { break };
                if let Ok(chunk) = &item {
                    let events = scan_chunk(&String::from_utf8_lossy(chunk));
                    if !message_start_forwarded && events.iter().any(|event| event.name == "message_start") {
                        message_start_forwarded = true;
                    }
                    if events.iter().any(|event| matches!(event.name, "message_stop" | "error")) {
                        retry_activity.finish();
                    }
                } else {
                    retry_activity.finish();
                }
                yield item;
            }
            retry_activity.finish();
            return;
        };

        let mut attempt: u32 = 0;
        let mut retry_wait = ReconnectWaitState::default();
        let mut message_start_forwarded = false;
        let mut content_forwarded = false;
        let mut current: Option<ByteStream> = Some(initial);

        'attempts: loop {
            let byte_stream = match current.take() {
                Some(stream) => stream,
                None => break,
            };
            let translated = create_anthropic_sse_stream_from_responses_with_web_search_options(
                byte_stream,
                hosted_web_search_name.clone(),
                max_web_search_uses,
            );
            futures::pin_mut!(translated);

            // 本次尝试因可重试原因终止时的描述；None 表示尝试正常走完。
            let mut fail_reason: Option<String> = None;
            // 重连后的尝试对首个转换事件套用首包超时，防止上游连上后静默挂起。
            let mut awaiting_first_item = attempt > 0;

            loop {
                let next = if awaiting_first_item && !reconnector.first_byte_timeout.is_zero() {
                    let deadline =
                        tokio::time::Instant::now() + reconnector.first_byte_timeout;
                    let mut result = None;
                    let mut timed_out = true;
                    while tokio::time::Instant::now() < deadline {
                        let tick =
                            KEEPALIVE_INTERVAL.min(deadline - tokio::time::Instant::now());
                        match tokio::time::timeout(tick, translated.next()).await {
                            Ok(item) => {
                                result = item;
                                timed_out = false;
                                break;
                            }
                            Err(_) => {
                                if tokio::time::Instant::now() < deadline
                                {
                                    yield Ok(anthropic_sse("ping", &json!({"type": "ping"})));
                                }
                            }
                        }
                    }
                    if timed_out {
                        fail_reason = Some(format!(
                            "reconnected stream produced no output within {}s",
                            reconnector.first_byte_timeout.as_secs()
                        ));
                        break;
                    }
                    result
                } else {
                    // 正常流转期间的思考期心跳：上游静默时周期性向下游发 ping
                    // （Anthropic 协议允许任意时刻出现 ping），超过
                    // UPSTREAM_SILENCE_KEEPALIVE_LIMIT 后停发，让外层空闲超时接管。
                    let mut silent = Duration::ZERO;
                    loop {
                        match tokio::time::timeout(KEEPALIVE_INTERVAL, translated.next()).await {
                            Ok(item) => break item,
                            Err(_) => {
                                silent += KEEPALIVE_INTERVAL;
                                if (message_start_forwarded || attempt > 0)
                                    && silent <= UPSTREAM_SILENCE_KEEPALIVE_LIMIT
                                {
                                    yield Ok(anthropic_sse("ping", &json!({"type": "ping"})));
                                }
                            }
                        }
                    }
                };
                let Some(item) = next else {
                    break;
                };
                awaiting_first_item = false;

                let chunk = match item {
                    Ok(chunk) => chunk,
                    // 当前转换器从不产出 Err；防御性透传并终止。
                    Err(error) => {
                        retry_activity.finish();
                        yield Err(error);
                        return;
                    }
                };
                let text = String::from_utf8_lossy(&chunk);
                let mut forward = String::new();
                for event in scan_chunk(&text) {
                    if !content_forwarded && is_retryable_error_event(&event) {
                        fail_reason = Some(retry_failure_reason(&event));
                        break;
                    }
                    if event.name == "message_start" {
                        if message_start_forwarded {
                            // 重连后的新一轮生成会重新产生 message_start；
                            // 客户端已收到首轮的，抑制重复。
                            continue;
                        }
                        message_start_forwarded = true;
                    } else if event.name != "ping" {
                        content_forwarded = true;
                    }
                    if matches!(event.name, "message_stop" | "error") {
                        retry_activity.finish();
                    }
                    forward.push_str(&event.raw);
                }
                if !forward.is_empty() {
                    yield Ok(Bytes::from(forward));
                }
                if fail_reason.is_some() {
                    break;
                }
            }

            let Some(mut reason) = fail_reason else {
                // 尝试正常结束（成功完成，或不可重试的错误已透传）。
                break 'attempts;
            };

            loop {
                let retry_limit = reconnector.retry_limit();
                if reconnector.exhausted(attempt, &retry_wait, false) {
                    retry_activity.emit(
                        "anthropic_messages",
                        "retries_exhausted",
                        attempt,
                        retry_limit,
                        Some("transport_retry_exhausted"),
                    );
                    log::error!(
                        "[Claude/Responses] stream failed after {attempt} reconnect attempt(s): {reason}"
                    );
                    retry_activity.finish();
                    yield Ok(anthropic_error_sse(
                        &format!(
                            "Responses upstream stream failed after {attempt} reconnect attempt(s): {reason}"
                        ),
                        "stream_error",
                    ));
                    break 'attempts;
                }
                attempt = attempt.saturating_add(1);
                log::warn!(
                    "[Claude/Responses] upstream stream dropped before any content reached the client ({reason}); reconnecting (attempt {attempt}/{retry_limit})"
                );
                retry_activity.emit(
                    "anthropic_messages",
                    "retry_scheduled",
                    attempt,
                    retry_limit,
                    Some("stream_interrupted"),
                );
                // Anthropic permits ping before message_start during a scheduled retry.
                let connect_result = {
                    let progress = reconnector.connect_with_keepalives(
                        &mut retry_wait,
                        &mut retry_activity,
                        ReconnectStage::ClaudeResponses,
                        attempt,
                        false,
                        false,
                    );
                    futures::pin_mut!(progress);
                    loop {
                        match progress.next().await.expect("reconnect attempt reports its result") {
                            ReconnectProgress::Heartbeat => yield Ok(anthropic_sse("ping", &json!({"type": "ping"}))),
                            ReconnectProgress::Finished(result) => break result,
                        }
                    }
                };
                match connect_result {
                    Ok((stream, _)) => {
                        current = Some(stream);
                        continue 'attempts;
                    }
                    Err(failure) => {
                        reason = failure.reason.clone();
                        if let Some(terminal) = failure.terminal {
                            retry_activity.finish();
                            yield Ok(terminal.anthropic());
                            break 'attempts;
                        }
                    }
                }
            }
        }
        retry_activity.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_usage_gets_codex_detail_fields_without_overwriting_upstream() {
        let payload = json!({
            "type": "response.completed",
            "response": {"id": "resp-1", "status": "completed"},
            "usage": {"input_tokens": 30, "output_tokens": 12, "total_tokens": 42}
        });
        let block = Bytes::from(format!("event: response.completed\ndata: {payload}\n\n"));
        let (bytes, updated) = with_codex_usage_details(&block, Some(&payload));
        let updated = updated.expect("normalized terminal payload");
        let usage = &updated["usage"];
        assert_eq!(usage["input_tokens"], 30);
        assert_eq!(usage["output_tokens"], 12);
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(usage["output_tokens_details"]["reasoning_tokens"], 0);
        assert_eq!(usage["output_tokens_details"]["text_tokens"], 12);
        assert!(String::from_utf8_lossy(&bytes).starts_with("event: response.completed\ndata: "));
        assert_eq!(raw_responses_sse_payload(&bytes).unwrap(), updated);

        // A gateway that already supplies the details keeps its exact bytes.
        let complete = json!({
            "type": "response.completed",
            "usage": {
                "input_tokens": 30, "output_tokens": 12,
                "input_tokens_details": {"cached_tokens": 20},
                "output_tokens_details": {"reasoning_tokens": 4, "text_tokens": 8}
            }
        });
        let complete_block =
            Bytes::from(format!("event: response.completed\ndata: {complete}\n\n"));
        let (unchanged_bytes, unchanged) =
            with_codex_usage_details(&complete_block, Some(&complete));
        assert_eq!(unchanged_bytes, complete_block);
        assert_eq!(unchanged.unwrap(), complete);

        // Non-terminal frames are never rewritten.
        let delta = json!({"type":"response.output_text.delta","delta":"hi"});
        let delta_block = Bytes::from(format!(
            "event: response.output_text.delta\ndata: {delta}\n\n"
        ));
        let (same, same_payload) = with_codex_usage_details(&delta_block, Some(&delta));
        assert_eq!(same, delta_block);
        assert_eq!(same_payload.unwrap(), delta);
    }

    #[test]
    fn native_error_normalization_retains_response_metadata() {
        let payload = json!({"type":"response.error","response":{"id":"resp-upstream","model":"model-a","usage":{"input_tokens":10,"output_tokens":5},"error":{"code":"server_error","message":"failed"}}});
        let block = Bytes::from(format!("event: response.error\ndata: {payload}\n\n"));
        let (event, payload) = raw_responses_sse_event_and_payload(&block);
        let normalized = native_responses_client_failure(
            block,
            event.as_deref(),
            payload.as_ref(),
            Some("resp-created"),
        );
        let result = raw_responses_sse_payload(&normalized).unwrap();
        assert_eq!(result["response"]["id"], "resp-upstream");
        assert_eq!(result["response"]["model"], "model-a");
        assert_eq!(result["response"]["usage"]["input_tokens"], 10);
    }

    #[test]
    fn native_error_normalization_projects_pending_over_mixed_nested_error() {
        let payload = json!({
            "type": "error",
            "code": "cc_switch_response_pending",
            "message": "request outcome unknown",
            "error": {"code": "server_error", "message": "safe to retry"},
        });
        let block = Bytes::from(format!("event: error\ndata: {payload}\n\n"));
        let normalized =
            native_responses_client_failure(block, Some("error"), Some(&payload), None);
        let result = raw_responses_sse_payload(&normalized).unwrap();
        assert_eq!(result["response"]["error"]["code"], "response_pending");
        assert_eq!(result["response"]["error"]["retryable"], false);
        assert!(!result["response"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("safe to retry"));
    }

    #[test]
    fn reconnect_error_prioritizes_pending_over_permanent_status() {
        let failure = ReconnectFailure::from_error(
            &ProxyError::UpstreamError {
                status: 503,
                body: Some(r#"{"code":"cc_switch_response_pending","error":{"code":"server_error","message":"retry"}}"#.to_string()),
            },
            true,
        );
        assert_eq!(
            failure.terminal.map(|terminal| terminal.code),
            Some("response_pending")
        );
        assert!(!failure.capacity_retryable);
    }
    use futures::stream;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn create_resilient_anthropic_sse_stream_from_responses(
        initial: ByteStream,
        reconnector: Option<StreamReconnector>,
    ) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
        create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context(
            initial,
            reconnector,
            None,
            None,
            None,
        )
    }

    fn sse(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn diagnostic_context(trace: &str) -> StreamLogContext {
        StreamLogContext {
            request_trace: trace.to_string(),
            session_id: "fixture-shared-session".to_string(),
            provider_id: "fixture-provider".to_string(),
            model: "fixture-model".to_string(),
            admission: None,
        }
    }

    fn take_stream_diagnostics(trace: &str) -> Vec<CapturedStreamDiagnostic> {
        TEST_STREAM_DIAGNOSTICS.with(|events| {
            events
                .take()
                .into_iter()
                .filter(|(_, fields)| fields.get("trace").is_some_and(|value| value == trace))
                .collect()
        })
    }

    fn assert_stream_outcome(
        events: &[CapturedStreamDiagnostic],
        expected: &str,
        expected_attempt: &str,
    ) {
        let outcomes: Vec<_> = events
            .iter()
            .filter(|(event, _)| event == "stream_outcome")
            .collect();
        assert_eq!(outcomes.len(), 1, "{events:?}");
        let fields = &outcomes[0].1;
        assert_eq!(fields["outcome"], expected);
        assert_eq!(fields["attempt"], expected_attempt);
        assert_eq!(fields["stage"], "native_responses");
        assert_eq!(fields["observation"], "proxy_stream");
        assert_eq!(
            fields.len(),
            5,
            "outcomes contain only fixed metadata: {fields:?}"
        );
    }

    fn capacity_pressure_failure() -> String {
        sse(
            "response.failed",
            json!({
                "type":"response.failed", "response":{
                    "status":"failed", "error":{
                        "code":"server_is_overloaded", "type":"server_is_overloaded",
                        "message":"Servers are currently overloaded"
                    }
                }
            }),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn native_stream_outcome_correlates_gateway_retry_and_completion() {
        let _metrics = retries::TestRetries::new(true);
        let trace = "gateway-retry-completion";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let recovered = [
            created(),
            text_delta("fixture recovered output"),
            completed(),
        ]
        .concat();
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("server_is_overloaded"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let metrics = retries::snapshot();
        assert_eq!(metrics.stream_scheduled, 1);
        assert_eq!(metrics.stream_dispatched, 1);
        assert_eq!(metrics.stream_exhausted, 0);
        assert!(metrics.latest_at.is_some());
        let events = take_stream_diagnostics(trace);
        assert_stream_outcome(&events, "completed", "1");
        let attempts: Vec<_> = events
            .iter()
            .filter(|(event, _)| event.starts_with("stream_retry_"))
            .collect();
        assert_eq!(attempts.len(), 2, "{events:?}");
        assert_eq!(attempts[0].0, "stream_retry_scheduled");
        assert_eq!(attempts[0].1["reason_class"], "capacity_pressure");
        assert_eq!(attempts[1].0, "stream_retry_dispatch");
        assert_eq!(attempts[1].1["transport"], "fixture");
        for (_, fields) in attempts {
            assert_eq!(fields["trace"], trace);
            assert_eq!(fields["provider"], "fixture-provider");
            assert_eq!(fields["stage"], "native_responses");
            assert_eq!(fields["attempt"], "1");
            assert_eq!(fields.len(), 5, "only bounded diagnostic metadata");
        }
        assert!(events
            .iter()
            .any(|(event, _)| event == "upstream_sse_error"));
        assert!(events.iter().any(|(event, fields)| {
            event == "capacity_retry_decision" && fields["reason"] == "retry_started"
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn native_gateway_capacity_pressure_returns_terminal_error_without_replay() {
        let _metrics = retries::TestRetries::new(true);
        for (code, trace) in [
            ("gateway_concurrency_limit", "gateway-concurrency-no-replay"),
            ("gateway_queue_full", "gateway-queue-full-no-replay"),
        ] {
            take_stream_diagnostics(trace);
            let failure = sse(
                "response.failed",
                json!({
                    "type":"response.failed", "response":{
                        "status":"failed", "error":{
                            "code": code,
                            "message":"Gateway capacity rejected the request, please retry later"
                        }
                    }
                }),
            );
            let recovered = [created(), text_delta("must not replay"), completed()].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
            let started = tokio::time::Instant::now();
            let output = collect(create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[&failure]),
                Some(reconnector.with_capacity_retry(true)),
                Some(diagnostic_context(trace)),
                true,
            ))
            .await;
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(output.contains(code));
            assert!(!output.contains("must not replay"));
            let metrics = retries::snapshot();
            assert_eq!(metrics.stream_scheduled, 0);
            assert_eq!(metrics.stream_dispatched, 0);
            let events = take_stream_diagnostics(trace);
            assert_stream_outcome(&events, "upstream_failed", "0");
            assert!(events.iter().any(|(event, fields)| {
                event == "capacity_retry_decision" && fields["reason"] == code
            }));
            assert!(!events
                .iter()
                .any(|(event, _)| event == "stream_retry_scheduled"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_gateway_capacity_pressure_updates_admission_without_reconnector() {
        let mut provider = crate::provider::Provider::with_id(
            "stream-admission-test".to_string(),
            "Stream admission test".to_string(),
            json!({"base_url":"https://example.test"}),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_traffic_policy: Some(crate::provider::CodexTrafficPolicy {
                admission_enabled: Some(true),
                max_in_flight: Some(2),
                max_queue_wait_ms: Some(1_000),
                ..Default::default()
            }),
            ..Default::default()
        });
        let router = std::sync::Arc::new(crate::proxy::provider_router::ProviderRouter::new(
            std::sync::Arc::new(crate::database::Database::memory().unwrap()),
        ));
        let permit = router
            .acquire_codex_session_admission(&provider, "codex", "stream-session")
            .await
            .unwrap()
            .unwrap();
        let admission = CodexAdmissionRetryHandle::new_for_stream_test(
            router.clone(),
            &provider,
            "codex",
            "stream-session",
            Some(permit),
        );
        let failure = sse(
            "response.failed",
            json!({
                "type":"response.failed", "response":{
                    "status":"failed", "error":{
                        "code":"gateway_concurrency_limit",
                        "message":"Gateway capacity rejected the request"
                    }
                }
            }),
        );
        let context = StreamLogContext {
            request_trace: "stream-admission-test".to_string(),
            session_id: "stream-session".to_string(),
            model: "fixture-model".to_string(),
            provider_id: provider.id.clone(),
            admission: Some(admission),
        };

        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            None,
            Some(context),
            false,
        ))
        .await;

        assert!(output.contains("gateway_concurrency_limit"));
        let snapshot = router.codex_admission_snapshot().await;
        assert_eq!(snapshot.capacity_downgrades, 1);
        assert_eq!(snapshot.active, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn native_stream_outcome_uses_failed_sse_inside_http_ok() {
        let trace = "gateway-permanent-failure";
        take_stream_diagnostics(trace);
        let failure = sse(
            "response.failed",
            json!({
                "type":"response.failed", "response":{
                    "status":"failed", "error":{
                        "code":"gateway_concurrency_limit", "type":"authentication_error",
                        "message":"fixture authentication rejected"
                    }
                }
            }),
        );
        let response = streamed_response(&[&failure]);
        assert_eq!(response.status(), http::StatusCode::OK);
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let output = collect(create_resilient_responses_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert!(output.contains("event: response.failed"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let events = take_stream_diagnostics(trace);
        assert_stream_outcome(&events, "upstream_failed", "0");
        assert!(events.iter().any(|(event, fields)| {
            event == "capacity_retry_decision" && fields["reason"] == "not_capacity"
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn native_stream_outcome_records_cancellation_during_capacity_wait() {
        let _metrics = retries::TestRetries::new(true);
        let trace = "gateway-wait-cancelled";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let mut stream = Box::pin(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ));
        assert!(stream.next().await.unwrap().unwrap().starts_with(b": ping"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(stream);
        let metrics = retries::snapshot();
        assert_eq!(metrics.stream_scheduled, 1);
        assert_eq!(metrics.stream_dispatched, 0);
        assert_eq!(metrics.stream_exhausted, 0);
        let events = take_stream_diagnostics(trace);
        assert_stream_outcome(&events, "cancelled", "1");
        let attempts: Vec<_> = events
            .iter()
            .filter(|(event, _)| event.starts_with("stream_retry_"))
            .collect();
        assert_eq!(attempts.len(), 1, "{events:?}");
        assert_eq!(attempts[0].0, "stream_retry_scheduled");
        assert_eq!(attempts[0].1["attempt"], "1");
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_retry_preflight_rejection_is_not_transport_dispatch() {
        let _metrics = retries::TestRetries::new(true);
        let trace = "gateway-retry-preflight-rejected";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let reconnector = StreamReconnector::new(
            Box::new(|| {
                Box::pin(async { Err(ProxyError::AuthError("fixture auth rejected".into())) })
            }),
            Duration::ZERO,
        );
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert!(output.contains("authentication_error"));
        let metrics = retries::snapshot();
        assert_eq!(metrics.stream_scheduled, 1);
        assert_eq!(metrics.stream_dispatched, 0);
        assert_eq!(metrics.stream_exhausted, 0);
        let events = take_stream_diagnostics(trace);
        assert_stream_outcome(&events, "upstream_failed", "1");
        assert!(events
            .iter()
            .any(|(event, _)| event == "stream_retry_scheduled"));
        assert!(!events
            .iter()
            .any(|(event, _)| event == "stream_retry_dispatch"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_retry_does_not_log_attempts_without_context() {
        TEST_STREAM_DIAGNOSTICS.with(|events| events.borrow_mut().clear());
        let failure = capacity_pressure_failure();
        let recovered = [created(), text_delta("fixture output"), completed()].concat();
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            None,
            true,
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(output.contains("event: response.completed"));
        TEST_STREAM_DIAGNOSTICS.with(|events| assert!(events.borrow().is_empty()));
    }

    #[tokio::test(start_paused = true)]
    async fn native_stream_outcome_rejects_malformed_completed_terminal() {
        let trace = "invalid-completion-terminal";
        take_stream_diagnostics(trace);
        let invalid = sse(
            "response.completed",
            json!({
                "type":"response.completed", "response":{"status":"failed"}
            }),
        );
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&invalid]),
            None,
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert!(output.contains("event: response.failed"));
        assert!(!output.contains("event: response.completed"));
        assert_stream_outcome(&take_stream_diagnostics(trace), "protocol_error", "0");
    }

    #[tokio::test(start_paused = true)]
    async fn native_stream_outcome_distinguishes_concurrent_requests_in_one_session() {
        let traces = ["concurrent-request-a", "concurrent-request-b"];
        take_stream_diagnostics(traces[0]);
        let completed = [created(), text_delta("fixture first output"), completed()].concat();
        let incomplete = [
            created(),
            sse(
                "response.incomplete",
                json!({
                    "type":"response.incomplete", "response":{"status":"incomplete"}
                }),
            ),
        ]
        .concat();
        let first = create_resilient_responses_sse_stream_with_context(
            delayed_chunks(": first\n\n", Duration::from_millis(1), &completed),
            None,
            Some(diagnostic_context(traces[0])),
            true,
        );
        let second = create_resilient_responses_sse_stream_with_context(
            delayed_chunks(": second\n\n", Duration::from_millis(2), &incomplete),
            None,
            Some(diagnostic_context(traces[1])),
            true,
        );
        let (first, second) = tokio::join!(collect(first), collect(second));
        assert!(first.contains("event: response.completed"));
        assert!(second.contains("event: response.incomplete"));
        let events = TEST_STREAM_DIAGNOSTICS.with(|events| events.take());
        for (trace, outcome) in [(traces[0], "completed"), (traces[1], "incomplete")] {
            let matching: Vec<_> = events
                .iter()
                .filter(|(_, fields)| fields.get("trace").is_some_and(|value| value == trace))
                .cloned()
                .collect();
            assert_stream_outcome(&matching, outcome, "0");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_wait_dispatches_before_client_deadline_after_delayed_error() {
        let failure = capacity_pressure_failure();
        let recovered = [
            created(),
            text_delta("fixture recovered output"),
            completed(),
        ]
        .concat();
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream_with_context(
            Box::pin(futures::stream::once(async move {
                tokio::time::sleep(Duration::from_secs(20)).await;
                Ok(Bytes::from(failure))
            })),
            Some(reconnector.with_capacity_retry(true)),
            None,
            true,
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::from_secs(239));
        assert!(output.contains("fixture recovered output"));
        assert!(!output.contains("server_is_overloaded"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_retry_does_not_send_after_slow_preflight() {
        let trace = "gateway-deadline-preflight-overrun";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let sends = Arc::new(AtomicU32::new(0));
        let send_counter = sends.clone();
        let reconnector = StreamReconnector::new_with_retry_attempt(
            Box::new(move |attempt| {
                let send_counter = send_counter.clone();
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    attempt.begin_dispatch("fixture")?;
                    send_counter.fetch_add(1, Ordering::SeqCst);
                    Ok(streamed_response(&[&completed()]))
                })
            }),
            Duration::ZERO,
        );
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(started.elapsed(), Duration::from_secs(242));
        assert!(output.contains("server_is_overloaded"));
        let events = take_stream_diagnostics(trace);
        assert!(!events
            .iter()
            .any(|(event, _)| event == "stream_retry_dispatch"));
        assert_stream_outcome(&events, "upstream_failed", "1");
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_wait_returns_original_error_when_it_cannot_fit() {
        let trace = "gateway-deadline-no-fit";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream_with_context(
            Box::pin(futures::stream::once(async move {
                tokio::time::sleep(Duration::from_secs(40)).await;
                Ok(Bytes::from(failure))
            })),
            Some(reconnector.with_capacity_retry(true)),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(started.elapsed(), Duration::from_secs(40));
        assert!(output.contains("server_is_overloaded"));
        let events = take_stream_diagnostics(trace);
        assert!(events.iter().any(|(event, fields)| {
            event == "capacity_retry_decision"
                && fields["reason"] == CODEX_RESPONSES_CAPACITY_DEADLINE
        }));
        assert_stream_outcome(&events, "upstream_failed", "0");
    }

    #[tokio::test(start_paused = true)]
    async fn native_unlimited_retry_cannot_cross_the_capacity_dispatch_deadline() {
        let trace = "unlimited-capacity-deadline";
        take_stream_diagnostics(trace);
        let failure = capacity_pressure_failure();
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[&failure]))]);
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(
                reconnector
                    .with_capacity_retry(true)
                    .with_unlimited_reconnects(|| true),
            ),
            Some(diagnostic_context(trace)),
            true,
        ))
        .await;
        assert_eq!(started.elapsed(), Duration::from_secs(239));
        assert!(output.contains("server_is_overloaded"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let events = take_stream_diagnostics(trace);
        assert!(events.iter().any(|(event, fields)| {
            event == "capacity_retry_decision"
                && fields["reason"] == CODEX_RESPONSES_CAPACITY_DEADLINE
        }));
        assert_stream_outcome(&events, "upstream_failed", "1");
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_wait_does_not_shorten_explicit_retry_after() {
        let failure = capacity_pressure_failure();
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "5".parse().unwrap());
        let rejected = ProxyResponse::buffered(
            http::StatusCode::TOO_MANY_REQUESTS,
            headers,
            Bytes::from_static(br#"{"error":{"code":"server_is_overloaded","type":"server_is_overloaded","message":"Servers are currently overloaded"}}"#),
        );
        let (reconnector, calls) = scripted_reconnector(vec![Ok(rejected)]);
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            None,
            true,
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::from_secs(239));
        assert!(output.contains("server_is_overloaded"));
    }

    #[test]
    fn native_stream_outcome_is_unknown_when_never_polled() {
        let trace = "unpolled-stream";
        take_stream_diagnostics(trace);
        let stream = create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[]),
            None,
            Some(diagnostic_context(trace)),
            true,
        );
        drop(stream);
        assert_stream_outcome(&take_stream_diagnostics(trace), "unknown", "0");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_error_preserves_cause_in_client_terminal_without_proxy_retry() {
        for (event, payload) in [
            (
                "error",
                json!({"type":"error","error":{"type":"invalid_request_error","code":"invalid_prompt","message":"request rejected","param":"input"}}),
            ),
            (
                "response.error",
                json!({"type":"response.error","code":"server_error","message":"temporarily unavailable","param":null}),
            ),
        ] {
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let first = ok_chunks(&[created().as_str(), sse(event, payload.clone()).as_str()]);
            let out = collect(create_resilient_responses_sse_stream(
                first,
                Some(reconnector),
            ))
            .await;
            let failed = out
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .expect(
                    "Codex needs a response.failed terminal instead of an unhandled generic error",
                );
            let data: Value = serde_json::from_str(failed.split_once("data: ").unwrap().1).unwrap();
            let original = payload.get("error").unwrap_or(&payload);
            assert_eq!(data["response"]["error"]["code"], original["code"]);
            assert_eq!(data["response"]["error"]["message"], original["message"]);
            assert_eq!(data["response"]["error"]["param"], original["param"]);
            assert_eq!(data["response"]["status"], "failed");
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(!out.contains("event: response.completed"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn outer_native_error_stays_manual_after_stream_retry_normalization() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_stream, proxy_usage_limit_turns,
            recovery_reserved_for_test, TurnRecoveryContext,
        };

        for (event, cause, expected) in [
            ("error", "invalid_api_key", "authentication_error"),
            (
                "response.error",
                "context_length_exceeded",
                "context_length_exceeded",
            ),
        ] {
            let mut payload = json!({"type": event, "code": cause});
            let transient = json!({
                "code": "overloaded_error",
                "message": "Model is at capacity",
                "retryable": true,
            });
            if event == "error" {
                payload["error"] = transient;
            } else {
                payload["response"] = json!({"error": transient});
            }
            assert_eq!(terminal_error_code(event, &payload), Some(expected));

            let thread_id = uuid::Uuid::new_v4().to_string();
            let turn_id = uuid::Uuid::new_v4().to_string();
            let context = TurnRecoveryContext {
                session_id: thread_id.clone(),
                desktop_thread_id: thread_id.clone(),
                desktop_turn_id: Some(turn_id.clone()),
                recovery_id: uuid::Uuid::new_v4().to_string(),
                observed_at_ms: chrono::Utc::now().timestamp_millis(),
                model: "gpt-test".to_owned(),
                desktop_model: "gpt-test".to_owned(),
                provider_id: "provider-test".to_owned(),
                durable_provider_id: "provider-test".to_owned(),
                provider_fingerprint: "fingerprint-test".to_owned(),
                desktop_eligible: true,
                max_recoveries: 3,
            };
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let upstream = ok_chunks(&[&created(), &sse(event, payload)]);
            let retried = create_resilient_responses_sse_stream_with_context(
                upstream,
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
            );
            let output = collect(observe_responses_turn_stream(retried, context)).await;
            let failure = output
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
                .expect("expected normalized client failure");
            let reserved = recovery_reserved_for_test(&thread_id);
            let candidate = proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == thread_id);
            mark_turn_completed(&thread_id);

            assert_eq!(
                terminal_error_code("response.failed", &failure),
                Some(expected)
            );
            assert_eq!(failure["response"]["error"]["retryable"], false);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(!reserved, "authoritative rejection must not auto-continue");
            assert_eq!(candidate.map(|candidate| candidate.turn_id), Some(turn_id));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_native_terminal_keeps_recovery_exclusions_and_retry_veto() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_stream, proxy_usage_limit_turns,
            recovery_reserved_for_test, TurnRecoveryContext,
        };

        const EVENT: &str = "response.failed";
        for (status, outer, inner, expected, manual) in [
            (
                "in_progress",
                json!({"code": "cc_switch_response_pending"}),
                json!({"code": "overloaded_error", "retryable": true}),
                "response_pending",
                false,
            ),
            (
                "in_progress",
                json!({}),
                json!({"code": "cc_switch_response_result_unknown", "retryable": true}),
                "response_pending",
                false,
            ),
            (
                "cancelled",
                json!({}),
                json!({"code": "overloaded_error", "retryable": true}),
                "cancelled",
                false,
            ),
            (
                "in_progress",
                json!({"retryable": false}),
                json!({"code": "overloaded_error", "retryable": true}),
                "upstream_terminal_status_mismatch",
                true,
            ),
        ] {
            let mut payload = outer;
            payload["type"] = json!(EVENT);
            payload["response"] = json!({"status": status, "error": inner});
            assert!(matches!(
                classify_native_responses_terminal(
                    EVENT,
                    &payload,
                    NativeResponsesEvidence::default()
                ),
                Some(NativeResponsesTerminalDisposition::ProtocolError { .. })
            ));

            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let context = TurnRecoveryContext {
                session_id: thread.clone(),
                desktop_thread_id: thread.clone(),
                desktop_turn_id: Some(turn.clone()),
                recovery_id: uuid::Uuid::new_v4().to_string(),
                observed_at_ms: chrono::Utc::now().timestamp_millis(),
                model: "gpt-test".to_owned(),
                desktop_model: "gpt-test".to_owned(),
                provider_id: "provider-test".to_owned(),
                durable_provider_id: "provider-test".to_owned(),
                provider_fingerprint: "fingerprint-test".to_owned(),
                desktop_eligible: true,
                max_recoveries: 3,
            };
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let retried = create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[&created(), &sse(EVENT, payload)]),
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
            );
            let output = collect(observe_responses_turn_stream(retried, context)).await;
            let reserved = recovery_reserved_for_test(&thread);
            let candidate = proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == thread);
            mark_turn_completed(&thread);

            let failure = output
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
                .expect("expected normalized client failure");
            assert_eq!(failure["response"]["status"], "failed");
            assert_eq!(failure["response"]["error"]["code"], expected);
            assert_eq!(failure["response"]["error"]["retryable"], false);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(!reserved, "an authoritative guard must not auto-continue");
            assert_eq!(
                candidate.map(|candidate| candidate.turn_id),
                manual.then_some(turn)
            );
        }
    }

    #[tokio::test]
    async fn malformed_native_terminal_without_veto_keeps_generic_protocol_failure() {
        let payload = json!({"type":"response.failed", "response":{
            "status": "in_progress", "error": {"code":"overloaded_error", "retryable": true}
        }});
        let output = collect(create_resilient_responses_sse_stream(
            ok_chunks(&[&created(), &sse("response.failed", payload)]),
            None,
        ))
        .await;
        let failure = output
            .split("\n\n")
            .find(|block| block.starts_with("event: response.failed"))
            .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
            .expect("expected normalized client failure");
        assert_eq!(failure["response"]["status"], "failed");
        assert_eq!(failure["response"]["id"], "resp_1");
        assert_eq!(
            failure["response"]["error"]["code"],
            "upstream_terminal_status_mismatch"
        );
        assert!(failure["response"]["error"].get("retryable").is_none());
    }

    fn created() -> String {
        sse(
            "response.created",
            json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5"}}),
        )
    }

    fn empty_progress(event: &str, status: &str) -> String {
        sse(
            event,
            json!({"type":event,"response":{"id":"resp_1","status":status,"output":[],"error":null}}),
        )
    }

    fn text_delta(text: &str) -> String {
        sse(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","delta": text}),
        )
    }

    fn completed() -> String {
        sse(
            "response.completed",
            json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":3,"output_tokens":2}}}),
        )
    }

    fn capacity_failed(error_type: &str, message: &str) -> String {
        sse(
            "response.failed",
            json!({
                "type":"response.failed",
                "response":{
                    "status":"failed",
                    "error":{"type":error_type,"message":message}
                }
            }),
        )
    }

    fn ok_chunks(parts: &[&str]) -> ByteStream {
        let items: Vec<Result<Bytes, std::io::Error>> = parts
            .iter()
            .map(|part| Ok(Bytes::from(part.to_string())))
            .collect();
        Box::pin(stream::iter(items))
    }

    fn chunks_then_error(parts: &[&str]) -> ByteStream {
        let mut items: Vec<Result<Bytes, std::io::Error>> = parts
            .iter()
            .map(|part| Ok(Bytes::from(part.to_string())))
            .collect();
        items.push(Err(std::io::Error::other("error decoding response body")));
        Box::pin(stream::iter(items))
    }

    fn chunks_then_named_error(parts: &[&str], message: &str) -> ByteStream {
        let mut items: Vec<Result<Bytes, std::io::Error>> = parts
            .iter()
            .map(|part| Ok(Bytes::from(part.to_string())))
            .collect();
        items.push(Err(std::io::Error::other(message.to_string())));
        Box::pin(stream::iter(items))
    }

    /// head 立即到达，tail 在 `delay` 之后到达——模拟推理模型隐藏思考的静默窗口。
    fn delayed_chunks(head: &str, delay: Duration, tail: &str) -> ByteStream {
        let head = Bytes::from(head.to_string());
        let tail = Bytes::from(tail.to_string());
        Box::pin(
            stream::once(async move { Ok::<_, std::io::Error>(head) }).chain(stream::once(
                async move {
                    tokio::time::sleep(delay).await;
                    Ok(tail)
                },
            )),
        )
    }

    fn streamed_response(parts: &[&str]) -> ProxyResponse {
        let items: Vec<Result<Bytes, std::io::Error>> = parts
            .iter()
            .map(|part| Ok(Bytes::from(part.to_string())))
            .collect();
        ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            stream::iter(items),
        )
    }

    #[derive(Clone, Copy, Debug)]
    enum DevWatchdogProtocol {
        Responses,
        Chat,
        Anthropic,
        Translated,
    }

    const DEV_WATCHDOG_PROTOCOLS: [DevWatchdogProtocol; 4] = [
        DevWatchdogProtocol::Responses,
        DevWatchdogProtocol::Chat,
        DevWatchdogProtocol::Anthropic,
        DevWatchdogProtocol::Translated,
    ];

    fn dev_watchdog_frames(protocol: DevWatchdogProtocol) -> (String, String, String) {
        match protocol {
            DevWatchdogProtocol::Responses | DevWatchdogProtocol::Translated => {
                (created(), text_delta("redacted-output"), completed())
            }
            DevWatchdogProtocol::Chat => (
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n".into(),
                "data: {\"choices\":[{\"delta\":{\"content\":\"redacted-output\"}}]}\n\n".into(),
                "data: [DONE]\n\n".into(),
            ),
            DevWatchdogProtocol::Anthropic => (
                sse(
                    "message_start",
                    json!({"type":"message_start","message":{"id":"redacted-message"}}),
                ),
                sse(
                    "content_block_delta",
                    json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"redacted-output"}}),
                ),
                sse("message_stop", json!({"type":"message_stop"})),
            ),
        }
    }

    fn dev_watchdog_stream(
        protocol: DevWatchdogProtocol,
        initial: ByteStream,
        reconnector: StreamReconnector,
    ) -> ByteStream {
        let context = Some(StreamLogContext {
            request_trace: "redacted-request-trace".into(),
            session_id: "redacted-session".into(),
            provider_id: "redacted-provider".into(),
            model: "redacted-model".into(),
            admission: None,
        });
        match protocol {
            DevWatchdogProtocol::Responses => Box::pin(
                create_resilient_responses_sse_stream_with_context(
                    initial,
                    Some(reconnector),
                    context,
                    false,
                ),
            ),
            DevWatchdogProtocol::Chat => Box::pin(
                create_resilient_chat_sse_stream_with_context(initial, Some(reconnector), context),
            ),
            DevWatchdogProtocol::Anthropic => Box::pin(
                create_resilient_anthropic_upstream_sse_stream(
                    initial,
                    Some(reconnector),
                    false,
                    context,
                ),
            ),
            DevWatchdogProtocol::Translated => Box::pin(
                create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context(
                    initial,
                    Some(reconnector),
                    None,
                    None,
                    context,
                ),
            ),
        }
    }

    fn take_dev_watchdog_packets() -> Vec<Value> {
        TEST_DEV_RETRY_PACKETS.with(|packets| packets.take())
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_finished_stream_clears_the_matching_retry_identity() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, content, terminal) = dev_watchdog_frames(protocol);
            let recovered = [scaffold.clone(), content, terminal].concat();
            let response = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                stream::once(async move { Ok(Bytes::from(recovered)) })
                    .chain(stream::pending::<Result<Bytes, std::io::Error>>()),
            );
            let (reconnector, _) = scripted_reconnector(vec![Ok(response)]);
            let mut stream = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            );
            let terminal_marker = match protocol {
                DevWatchdogProtocol::Responses => "event: response.completed",
                DevWatchdogProtocol::Chat => "data: [DONE]",
                DevWatchdogProtocol::Anthropic | DevWatchdogProtocol::Translated => {
                    "event: message_stop"
                }
            };
            let mut finished = false;
            for _ in 0..16 {
                let chunk = stream.next().await.expect("terminal output").unwrap();
                if String::from_utf8_lossy(&chunk).contains(terminal_marker) {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "{protocol:?}: missing terminal output");

            let packets = take_dev_watchdog_packets();
            assert_eq!(
                packets
                    .iter()
                    .map(|packet| packet["event"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["retry_scheduled", "stream_finished"],
                "{protocol:?}: {packets:?}",
            );
            assert_eq!(packets[0]["key"], packets[1]["key"], "{protocol:?}");
            let serialized = serde_json::to_string(&packets).unwrap();
            for private in [
                "redacted-session",
                "redacted-provider",
                "redacted-model",
                "redacted-output",
            ] {
                assert!(!serialized.contains(private), "{protocol:?}");
            }
            drop(stream);
            assert!(take_dev_watchdog_packets().is_empty(), "{protocol:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_dropped_retry_clears_only_its_request_identity() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, _, _) = dev_watchdog_frames(protocol);
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let mut stream = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            );
            for _ in 0..8 {
                stream.next().await.expect("active retry output").unwrap();
                if TEST_DEV_RETRY_PACKETS.with(|packets| !packets.borrow().is_empty()) {
                    break;
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{protocol:?}: the scheduled-retry heartbeat must precede dispatch",
            );
            drop(stream);
            tokio::time::advance(Duration::from_secs(120)).await;
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{protocol:?}: cancellation during backoff must not leave a detached reconnect",
            );

            let packets = take_dev_watchdog_packets();
            assert_eq!(
                packets
                    .iter()
                    .map(|packet| packet["event"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["retry_scheduled", "stream_cancelled"],
                "{protocol:?}: {packets:?}",
            );
            assert_eq!(packets[0]["key"], packets[1]["key"], "{protocol:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_independent_requests_in_one_chat_have_distinct_keys() {
        take_dev_watchdog_packets();
        let mut keys = Vec::new();
        for _ in 0..2 {
            let (reconnector, _) = scripted_reconnector(vec![Ok(streamed_response(&[[
                created(),
                text_delta("redacted-output"),
                completed(),
            ]
            .concat()
            .as_str()]))]);
            collect(dev_watchdog_stream(
                DevWatchdogProtocol::Responses,
                chunks_then_error(&[created().as_str()]),
                reconnector,
            ))
            .await;
            let packets = take_dev_watchdog_packets();
            keys.push(packets[0]["key"].clone());
        }
        assert_ne!(keys[0], keys[1]);
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_socket_and_output_chunks_do_not_clear_an_active_retry() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, content, _) = dev_watchdog_frames(protocol);
            let body = [scaffold.clone(), content].concat();
            let recovered = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                stream::once(async move { Ok(Bytes::from(body)) })
                    .chain(stream::pending::<Result<Bytes, std::io::Error>>()),
            );
            let (reconnector, _) = scripted_reconnector(vec![Ok(recovered)]);
            let mut stream = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            );
            for _ in 0..16 {
                let chunk = stream.next().await.expect("active stream output").unwrap();
                if String::from_utf8_lossy(&chunk).contains("redacted-output") {
                    break;
                }
            }
            let packets = take_dev_watchdog_packets();
            assert_eq!(
                packets
                    .iter()
                    .map(|packet| packet["event"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["retry_scheduled"],
                "{protocol:?}: {packets:?}",
            );
            drop(stream);
            assert_eq!(
                take_dev_watchdog_packets()[0]["event"],
                "stream_cancelled",
                "{protocol:?}",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_cancelled_connect_clears_the_active_request() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, _, _) = dev_watchdog_frames(protocol);
            let calls = Arc::new(AtomicU32::new(0));
            let connected = calls.clone();
            let reconnector = StreamReconnector::new(
                Box::new(move || {
                    connected.fetch_add(1, Ordering::SeqCst);
                    Box::pin(futures::future::pending())
                }),
                Duration::ZERO,
            );
            let mut stream = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            );
            for _ in 0..8 {
                stream.next().await.expect("retry output").unwrap();
                if TEST_DEV_RETRY_PACKETS.with(|packets| !packets.borrow().is_empty()) {
                    break;
                }
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(1), stream.next())
                    .await
                    .is_err(),
                "{protocol:?}",
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{protocol:?}");
            drop(stream);

            let packets = take_dev_watchdog_packets();
            assert_eq!(
                packets
                    .iter()
                    .map(|packet| packet["event"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["retry_scheduled", "stream_cancelled"],
                "{protocol:?}: {packets:?}",
            );
            assert_eq!(packets[0]["key"], packets[1]["key"], "{protocol:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_exhausted_request_finishes_tracking_once() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, _, _) = dev_watchdog_frames(protocol);
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let items: Vec<_> = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            )
            .collect()
            .await;

            let packets = take_dev_watchdog_packets();
            assert_eq!(
                items.last().unwrap().is_err(),
                matches!(protocol, DevWatchdogProtocol::Anthropic),
                "{protocol:?}",
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                STREAM_MAX_RETRIES,
                "{protocol:?}"
            );
            assert_eq!(
                packets
                    .iter()
                    .filter(|packet| packet["event"] == "stream_finished")
                    .count(),
                1,
                "{protocol:?}: {packets:?}",
            );
            assert!(!packets
                .iter()
                .any(|packet| packet["event"] == "stream_cancelled"));
            assert_eq!(
                packets.first().unwrap()["key"],
                packets.last().unwrap()["key"],
                "{protocol:?}",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dev_watchdog_failed_terminal_finishes_before_yielding() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            take_dev_watchdog_packets();
            let (scaffold, _, _) = dev_watchdog_frames(protocol);
            let terminal = match protocol {
                DevWatchdogProtocol::Responses | DevWatchdogProtocol::Translated => sse(
                    "response.failed",
                    json!({"type":"response.failed","response":{"status":"failed","error":{"type":"authentication_error","message":"redacted-error"}}}),
                ),
                DevWatchdogProtocol::Chat | DevWatchdogProtocol::Anthropic => sse(
                    "error",
                    json!({"error":{"type":"authentication_error","message":"redacted-error"}}),
                ),
            };
            let recovered = [scaffold.clone(), terminal].concat();
            let response = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                stream::once(async move { Ok(Bytes::from(recovered)) })
                    .chain(stream::pending::<Result<Bytes, std::io::Error>>()),
            );
            let (reconnector, _) = scripted_reconnector(vec![Ok(response)]);
            let mut stream = dev_watchdog_stream(
                protocol,
                chunks_then_error(&[scaffold.as_str()]),
                reconnector,
            );
            let mut finished = false;
            for _ in 0..16 {
                let chunk = stream.next().await.expect("failure output").unwrap();
                if String::from_utf8_lossy(&chunk).contains("redacted-error") {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "{protocol:?}: missing failure output");
            let packets = take_dev_watchdog_packets();
            assert_eq!(
                packets
                    .iter()
                    .map(|packet| packet["event"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["retry_scheduled", "stream_finished"],
                "{protocol:?}: {packets:?}",
            );
            assert_eq!(packets[0]["key"], packets[1]["key"], "{protocol:?}");
            drop(stream);
            assert!(take_dev_watchdog_packets().is_empty(), "{protocol:?}");
        }
    }

    fn assert_upstream_error_diagnostic_fields(
        trace: &str,
        stage: &str,
        sse_event: &str,
        payload: Value,
        emit: fn(&StreamLogContext, &[u8], Option<&Value>, u32),
    ) {
        take_stream_diagnostics(trace);
        let context = diagnostic_context(trace);
        let block = sse(sse_event, payload.clone());
        emit(&context, block.as_bytes(), Some(&payload), 3);
        let events = take_stream_diagnostics(trace);
        assert_eq!(events.len(), 1);
        let (event, fields) = &events[0];
        assert_eq!(event, "upstream_sse_error");
        assert_eq!(fields["sse_event"], sse_event);
        assert!(
            !fields.contains_key("event"),
            "primary event must not be shadowed"
        );
        assert_eq!(fields["trace"], trace);
        assert_eq!(fields["stage"], stage);
        assert_eq!(fields["session"], context.session_id);
        assert_eq!(fields["provider"], context.provider_id);
        assert_eq!(fields["model"], context.model);
        assert_eq!(fields["attempt"], "3");
        assert_eq!(fields["error_type"], "policy_violation");
        assert_eq!(fields["message_class"], "policy_or_safety");
        let expected_hash = hex::encode(Sha256::digest(
            b"fixture-private prompt, token=fixture-secret policy rejection",
        ));
        assert_eq!(fields["message_hash"], expected_hash[..16]);
        assert_eq!(fields.len(), 10);
        for value in fields.values() {
            assert!(!value.contains("fixture-private"));
            assert!(!value.contains("fixture-secret"));
        }
    }

    #[test]
    fn upstream_sse_error_diagnostics_native_preserves_primary_event() {
        assert_upstream_error_diagnostic_fields(
            "native-unambiguous-error-event",
            "native_responses",
            "response.failed",
            json!({"type":"response.failed","response":{"error":{
                "type":"policy_violation",
                "message":"fixture-private prompt, token=fixture-secret policy rejection"
            }}}),
            log_native_responses_sse_error,
        );
    }

    #[test]
    fn upstream_sse_error_diagnostics_chat_preserves_primary_event() {
        assert_upstream_error_diagnostic_fields(
            "chat-unambiguous-error-event",
            "chat_completions",
            "error",
            json!({"error":{
                "type":"policy_violation",
                "message":"fixture-private prompt, token=fixture-secret policy rejection"
            }}),
            log_chat_upstream_error,
        );
    }

    #[test]
    fn native_responses_sse_error_diagnostic_is_redacted_and_classified() {
        let block = b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"policy_violation\",\"message\":\"secret prompt text\"}}}\n\n";

        let (_, payload) = raw_responses_sse_event_and_payload(block);
        let diagnostic = native_responses_sse_error_diagnostic(block, payload.as_ref())
            .expect("response.failed should produce a diagnostic");

        assert_eq!(diagnostic.event_name, "response.failed");
        assert_eq!(diagnostic.error_type, "policy_violation");
        assert_eq!(diagnostic.message_class, "policy_or_safety");
        assert_eq!(diagnostic.message_hash.len(), 16);
        assert!(!diagnostic.message_hash.contains("secret"));
    }

    /// 每次 connect 弹出脚本队列里的下一个结果。
    fn scripted_reconnector(
        script: Vec<Result<ProxyResponse, ProxyError>>,
    ) -> (StreamReconnector, Arc<AtomicU32>) {
        scripted_reconnector_with_timeout(script, Duration::ZERO)
    }

    fn scripted_reconnector_with_timeout(
        script: Vec<Result<ProxyResponse, ProxyError>>,
        first_byte_timeout: Duration,
    ) -> (StreamReconnector, Arc<AtomicU32>) {
        let calls = Arc::new(AtomicU32::new(0));
        let calls_clone = calls.clone();
        let script = Arc::new(Mutex::new(script));
        let reconnector = StreamReconnector::new_with_retry_attempt(
            Box::new(move |attempt| {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                let next = script
                    .lock()
                    .unwrap()
                    .pop()
                    .unwrap_or_else(|| Err(ProxyError::ForwardFailed("script empty".into())));
                Box::pin(async move {
                    attempt.begin_dispatch("fixture")?;
                    next.map_err(Into::into)
                })
            }),
            first_byte_timeout,
        );
        (reconnector, calls)
    }

    async fn collect(stream: impl Stream<Item = Result<Bytes, std::io::Error>>) -> String {
        futures::pin_mut!(stream);
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            out.push_str(&String::from_utf8_lossy(&item.unwrap()));
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_records_dns_once_and_ignores_ambiguous_delivery() {
        let provider = crate::provider::Provider::with_id(
            "stream-dns".into(),
            "Stream fixture".into(),
            json!({"base_url":"https://example.test"}),
            None,
        );
        let router = Arc::new(crate::proxy::provider_router::ProviderRouter::new(
            Arc::new(crate::database::Database::memory().unwrap()),
        ));
        let admission = CodexAdmissionRetryHandle::new_for_stream_test(
            router.clone(),
            &provider,
            "codex",
            "stream-session",
            None,
        );
        let cooldown = router.codex_provider_cooldown(&provider).unwrap();
        let (reconnector, calls) = scripted_reconnector(vec![
            Err(ProxyError::ResponsePending("dns error".into())),
            Err(ProxyError::ForwardFailed("dns error".into())),
            Err(ProxyError::ForwardFailed("dns error".into())),
        ]);
        let reconnector = reconnector.with_codex_admission(Some(admission.clone()));
        for (index, seconds) in [2, 4, 0].into_iter().enumerate() {
            admission.reacquire_before_send().await.unwrap();
            let attempt = StreamRetryAttempt {
                trace_and_provider: None,
                stage: "fixture",
                attempt: index as u32 + 1,
                dispatch_deadline: None,
            };
            assert!(reconnector.connect(attempt).await.is_err());
            assert_eq!(cooldown.remaining(), Duration::from_secs(seconds));
            tokio::time::advance(Duration::from_secs(seconds)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn transport_drop_before_content_retries_transparently() {
        let retry_body = [created(), text_delta("hello"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.matches("event: message_start").count(), 1);
        assert!(out.contains("hello"));
        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_reconnects_after_created_before_semantic_output() {
        let retry_body = [created(), text_delta("hello"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let first = chunks_then_error(&[created().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("hello"));
        assert!(out.contains("event: response.completed"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_replay_accepts_fragmented_sse_despite_json_media_type() {
        let body = Bytes::from([created(), text_delta("redacted-output"), completed()].concat());
        let fragments: Vec<_> = (0..body.len()).map(|i| Ok(body.slice(i..i + 1))).collect();
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let response =
            ProxyResponse::streamed(http::StatusCode::OK, headers, stream::iter(fragments));
        let (reconnector, calls) = scripted_reconnector(vec![Ok(response)]);
        let output = collect(create_resilient_responses_sse_stream(
            chunks_then_error(&[&created()]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(output.matches("event: response.created").count(), 1);
        assert!(output.contains("redacted-output"));
        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("event: response.failed"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_replay_accepts_fragmented_sse_after_declared_extension_field() {
        let body = Bytes::from(
            [
                "x-gateway: trace\r\n".to_owned(),
                created(),
                text_delta("recovered output"),
                completed(),
            ]
            .concat(),
        );
        let fragments = (0..body.len()).map(move |i| Ok(body.slice(i..i + 1)));
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        let replay =
            ProxyResponse::streamed(http::StatusCode::OK, headers, stream::iter(fragments));
        let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
        let output = collect(create_resilient_responses_sse_stream(
            chunks_then_error(&[&created()]),
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(output.matches("event: response.created").count(), 1);
        assert!(output.contains("recovered output"));
        assert!(output.contains("event: response.completed"));
        assert!(!output.contains("event: response.failed"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_success_status_json_replay_cannot_authorize_recovery_or_another_post() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_stream, proxy_usage_limit_turns,
            recovery_reserved_for_test, TurnRecoveryContext,
        };

        for (body, expected_code) in [
            (
                r#"{"status":"completed","id":"redacted-id"}"#,
                "response_pending",
            ),
            (
                r#"{"error":{"code":"response_pending","retryable":false}}"#,
                "response_pending",
            ),
            (
                r#"{"status":"cancelled","error":{"retryable":true}}"#,
                "cancelled",
            ),
            (
                r#"{"error":{"code":"model_at_capacity"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"in_progress","error":{"code":"model_at_capacity"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"failed","type":"response.completed","error":{"code":"model_at_capacity"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"failed","output":[{"type":"message"}],"error":{"code":"model_at_capacity"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"failed","incomplete_details":{"reason":"max_output_tokens"},"error":{"code":"model_at_capacity"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"failed","message":"Model is at capacity","error":{"code":"server_error"}}"#,
                "response_pending",
            ),
            (
                r#"{"object":"response","status":"failed","retryable":false,"error":{"code":"model_at_capacity"}}"#,
                "invalid_request_error",
            ),
        ] {
            let thread_id = uuid::Uuid::new_v4().to_string();
            let context = TurnRecoveryContext {
                session_id: thread_id.clone(),
                desktop_thread_id: thread_id.clone(),
                desktop_turn_id: Some(uuid::Uuid::new_v4().to_string()),
                recovery_id: uuid::Uuid::new_v4().to_string(),
                observed_at_ms: chrono::Utc::now().timestamp_millis(),
                model: "gpt-test".to_owned(),
                desktop_model: "gpt-test".to_owned(),
                provider_id: "provider-test".to_owned(),
                durable_provider_id: "provider-test".to_owned(),
                provider_fingerprint: "fingerprint-test".to_owned(),
                desktop_eligible: true,
                max_recoveries: 3,
            };
            // A JSON body with an SSE blank line used to pass through raw,
            // followed by a synthetic and otherwise eligible protocol error.
            let replay = streamed_response(&[&body[..1], &body[1..], "\n\n"]);
            let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
            let output = collect(observe_responses_turn_stream(
                create_resilient_responses_sse_stream(
                    chunks_then_error(&[&created()]),
                    Some(reconnector.with_capacity_retry(true)),
                ),
                context,
            ))
            .await;
            let failure = output
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
                .expect("expected a normalized replay veto");
            assert_eq!(failure["response"]["error"]["code"], expected_code);
            assert_eq!(failure["response"]["error"]["retryable"], false);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(!output.contains(body));
            assert!(!recovery_reserved_for_test(&thread_id));
            assert_eq!(
                proxy_usage_limit_turns()
                    .iter()
                    .any(|candidate| candidate.thread_id == thread_id),
                expected_code == "invalid_request_error",
                "only a settled rejection can appear as a manual failure: {body}"
            );
            mark_turn_completed(&thread_id);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_success_status_json_capacity_uses_remaining_retry_budget_and_backoff() {
        let body = r#"{"object":"response","status":"failed","id":"resp-rejected","output":[],"incomplete_details":null,"error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#;
        let initial = capacity_failed("model_at_capacity", "Model is at capacity");
        let recovered = [created(), text_delta("capacity-recovered"), completed()].concat();
        let wait_cap = Duration::from_secs(1);

        for max_retries in [1, 2] {
            let replay = streamed_response(&[&body[..1], &body[1..]]);
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Ok(replay)]);
            let started = tokio::time::Instant::now();
            let output = collect(create_resilient_responses_sse_stream(
                ok_chunks(&[&created(), &initial]),
                Some(
                    reconnector
                        .with_capacity_retry(true)
                        .with_capacity_retry_max_wait(wait_cap)
                        .with_max_retries(max_retries),
                ),
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), max_retries, "{output}");
            assert!(!output.contains("response_pending"), "{output}");
            if max_retries == 1 {
                assert!(output.contains("event: response.failed"), "{output}");
                assert!(output.contains("capacity_retry_exhausted"), "{output}");
                assert_eq!(started.elapsed(), backoff_delay(1));
                assert!(!output.contains("capacity-recovered"), "{output}");
            } else {
                assert_eq!(started.elapsed(), backoff_delay(1) + wait_cap);
                assert!(output.contains("capacity-recovered"), "{output}");
                assert!(output.contains("event: response.completed"), "{output}");
                assert!(!output.contains("event: response.failed"), "{output}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_chat_json_replay_after_heartbeat_never_dispatches_duplicate_post() {
        let body = r#"{"error":{"code":"response_pending","retryable":false}}"#;
        for suffix in ["", "\n\n"] {
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/event-stream"),
            );
            let mut tail = body.as_bytes()[8..].to_vec();
            tail.extend_from_slice(suffix.as_bytes());
            let replay = ProxyResponse::streamed(
                http::StatusCode::OK,
                headers,
                stream::iter([
                    Ok(Bytes::copy_from_slice(&body.as_bytes()[..8])),
                    Ok(Bytes::from(tail)),
                ]),
            );
            let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
            let (reconnector, _) = StreamReconnector::for_codex_chat_responses(Some(reconnector));
            let initial = chunks_then_error(&[
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            ]);
            let out = collect(create_resilient_chat_sse_stream_with_context(
                initial,
                reconnector,
                None,
            ))
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{suffix:?}: {out}");
            assert!(out.contains("response_pending"), "{suffix:?}: {out}");
            assert!(
                !out.contains("ccswitch_chat_stream_retries_exhausted"),
                "{suffix:?}: {out}"
            );
            assert!(
                !out.contains("ccswitch_chat_stream_interrupted"),
                "{suffix:?}: {out}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_chat_json_pending_replay_stays_nonretryable() {
        for (body, expected_code) in [
            (
                r#"{"status":"cancelled","error":{"code":"overloaded_error","retryable":true}}"#,
                "cancelled",
            ),
            (
                r#"{"status":"in_progress","error":{"code":"overloaded_error"}}"#,
                "response_pending",
            ),
            (
                r#"{"type":"response.in_progress","error":{"code":"overloaded_error"}}"#,
                "response_pending",
            ),
            (
                r#"{"response":{"status":"queued"},"error":{"code":"overloaded_error"}}"#,
                "response_pending",
            ),
            (
                r#"{"response":{"status":"failed","output":[{"type":"function_call"}]},"error":{"code":"overloaded_error"}}"#,
                "response_pending",
            ),
            (
                r#"{"choices":[],"error":{"code":"overloaded_error"}}"#,
                "response_pending",
            ),
            (r#"{"type":"error"}"#, "response_pending"),
        ] {
            let (out, calls) = codex_chat_replay_output(vec![streamed_response(&[body])], 2).await;
            assert_eq!(calls, 1, "{body}: {out}");
            let error = codex_chat_replay_terminal_error(&out);
            assert_eq!(error["code"], expected_code, "{body}: {out}");
            assert_eq!(error["retryable"], false, "{body}: {out}");
        }
    }

    async fn codex_chat_replay_output(
        replays: Vec<ProxyResponse>,
        retry_limit: u32,
    ) -> (String, u32) {
        use super::super::streaming_codex_chat::create_responses_sse_stream_from_chat;

        let (reconnector, calls) =
            scripted_reconnector(replays.into_iter().rev().map(Ok).collect());
        let (reconnector, _) = StreamReconnector::for_codex_chat_responses(Some(
            reconnector
                .with_max_retries(retry_limit)
                .with_capacity_retry(true),
        ));
        let upstream = create_resilient_chat_sse_stream_with_context(
            chunks_then_error(&[]),
            reconnector,
            None,
        );
        let output = collect(create_responses_sse_stream_from_chat(upstream)).await;
        (output, calls.load(Ordering::SeqCst))
    }

    fn codex_chat_replay_terminal_error(output: &str) -> Value {
        let mut terminal_events = output
            .split("\n\n")
            .filter(|block| block.starts_with("event: response.failed"));
        let mut failure = terminal_events
            .next()
            .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
            .unwrap_or_else(|| panic!("expected a translated replay failure: {output}"));
        assert!(terminal_events.next().is_none(), "{output}");
        assert!(!output.contains("event: response.completed"), "{output}");
        failure["response"]["error"].take()
    }

    #[tokio::test(start_paused = true)]
    async fn codex_chat_json_replay_preserves_terminal_failure_and_quota_evidence() {
        use super::super::codex_terminal::deferred_usage_limit_period;

        for (body, expected_code, denied, period) in [
            (
                r#"{"error":{"code":"server_error","message":"Provider rejected this request.","retryable":false}}"#,
                "server_error",
                true,
                None,
            ),
            (
                r#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit reached."}}"#,
                "usage_limit_reached",
                false,
                Some("Daily"),
            ),
        ] {
            let replay = streamed_response(&[&body[..1], &body[1..], "\r\n\r\n"]);
            let (out, calls) = codex_chat_replay_output(vec![replay], 2).await;
            assert_eq!(calls, 1, "{out}");
            let error = codex_chat_replay_terminal_error(&out);
            assert_eq!(error["code"], expected_code, "{out}");
            assert_eq!(error.get("retryable").is_some(), denied, "{out}");
            if denied {
                assert_eq!(error["retryable"], false, "{out}");
            }
            assert_eq!(
                deferred_usage_limit_period(
                    "response.failed",
                    &json!({"response": {"error": error}})
                )
                .map(|period| period.as_str()),
                period,
                "{out}",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_chat_json_capacity_replay_uses_the_remaining_retry_budget() {
        let overload = || {
            streamed_response(&[
                r#"{"error":{"type":"overloaded_error","code":"model_at_capacity","message":"The model is at capacity."}}"#,
            ])
        };
        let success = streamed_response(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ]);
        let (out, calls) = codex_chat_replay_output(vec![overload(), success], 2).await;
        assert_eq!(calls, 2, "{out}");
        assert!(out.contains("recovered"), "{out}");
        assert!(out.contains("event: response.completed"), "{out}");
        assert!(!out.contains("event: response.failed"), "{out}");

        let (out, calls) = codex_chat_replay_output(vec![overload()], 1).await;
        assert_eq!(calls, 1, "{out}");
        let error = codex_chat_replay_terminal_error(&out);
        assert_eq!(error["code"], "model_at_capacity", "{out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_unverified_empty_or_unreadable_replay_stops_after_one_post() {
        for failed_body in [false, true] {
            let chunks = failed_body.then(|| Err(std::io::Error::other("redacted")));
            let replay = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                stream::iter(chunks),
            );
            let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
            let output = collect(create_resilient_responses_sse_stream(
                chunks_then_error(&[&created()]),
                Some(reconnector),
            ))
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(output.contains("response_pending"), "{output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_replay_prefix_uses_total_deadline_without_another_post() {
        let prefix_timeout = Duration::from_secs(12);
        let replay = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(b"e"));
                tokio::time::sleep(Duration::from_secs(8)).await;
                yield Ok(Bytes::from_static(b"v"));
                tokio::time::sleep(Duration::from_secs(8)).await;
                yield Ok(Bytes::from_static(b"ent: response.completed\n\n"));
            },
        );
        let (reconnector, calls) =
            scripted_reconnector_with_timeout(vec![Ok(replay)], prefix_timeout);
        let started = tokio::time::Instant::now();
        let output = collect(create_resilient_responses_sse_stream(
            chunks_then_error(&[&created()]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(started.elapsed(), backoff_delay(1) + prefix_timeout);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(output.contains("response_pending"), "{output}");
        assert!(output.contains(": ping\n\n"), "{output}");
        assert!(!output.contains("event: response.completed"), "{output}");
    }

    #[tokio::test]
    async fn native_replay_json_probe_stops_reading_at_byte_limit() {
        for stage in [
            ReconnectStage::NativeResponses,
            ReconnectStage::CodexAnthropic,
            ReconnectStage::CodexChatCompletions,
        ] {
            assert!(stage.verifies_codex_sse());
            for chunks in [
                RECONNECT_ERROR_BODY_LIMIT + 1,
                RECONNECT_ERROR_BODY_LIMIT * 4,
            ] {
                let reads = Arc::new(AtomicU32::new(0));
                let counted = reads.clone();
                let stream = stream::iter((0..chunks).map(move |i| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(Bytes::from_static(if i == 0 { b"{" } else { b" " }))
                }));
                let response =
                    ProxyResponse::streamed(http::StatusCode::OK, http::HeaderMap::new(), stream);
                let failure = match inspect_codex_replay_response(response, stage).await {
                    Err(failure) => failure,
                    Ok(_) => panic!("unbounded JSON must not enter the SSE pipeline"),
                };
                assert_eq!(failure.terminal.unwrap().code, "response_pending");
                assert_eq!(
                    reads.load(Ordering::SeqCst) as usize,
                    RECONNECT_ERROR_BODY_LIMIT + 1
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn chat_reconnects_after_role_only_eof_or_transport_error() {
        let role = "data: {\"id\":\"chat_1\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n";
        let retry = concat!(
            "data: {\"id\":\"chat_2\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"id\":\"chat_2\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"content\":\"recovered chat\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        for initial in [ok_chunks(&[role]), chunks_then_error(&[role])] {
            let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[retry]))]);
            let out = collect(create_resilient_chat_sse_stream_with_context(
                initial,
                Some(reconnector),
                None,
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(out.matches("\"role\":\"assistant\"").count(), 1);
            assert!(out.contains("recovered chat"));
            assert!(out.contains("data: [DONE]"));
            assert!(!out.contains("ccswitch_chat_stream_"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn chat_does_not_reconnect_after_semantic_output() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let initial = chunks_then_error(&[
            "data: {\"id\":\"chat_1\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"id\":\"chat_1\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"content\":\"already visible\"}}]}\n\n",
        ]);

        let out = collect(create_resilient_chat_sse_stream_with_context(
            initial,
            Some(reconnector),
            None,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("already visible"));
        assert!(out.contains("ccswitch_chat_stream_interrupted"));
    }

    #[tokio::test(start_paused = true)]
    async fn chat_retry_exhaustion_emits_terminal_error() {
        let (reconnector, calls) =
            scripted_reconnector(vec![Err(ProxyError::ForwardFailed("retry failed".into()))]);
        let reconnector = reconnector.with_max_retries(1);
        let initial = chunks_then_error(&[
            "data: {\"id\":\"chat_1\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
        ]);

        let out = collect(create_resilient_chat_sse_stream_with_context(
            initial,
            Some(reconnector),
            None,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("ccswitch_chat_stream_retries_exhausted"));
        assert!(out.contains("data: [DONE]"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_failure_after_created_reconnects_when_enabled() {
        let retry_body = [created(), text_delta("recovered"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let first = ok_chunks(&[
            created().as_str(),
            capacity_failed(
                "server_is_overloaded",
                "Our servers are currently overloaded. Please try again later.",
            )
            .as_str(),
        ]);

        let out = collect(create_resilient_responses_sse_stream_with_context(
            first,
            Some(reconnector),
            None,
            true,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("recovered"));
        assert!(
            out.matches(": ping").count() >= 23,
            "capacity wait must keep the downstream byte stream alive"
        );
        assert!(!out.contains("server_is_overloaded"));
    }

    #[tokio::test(start_paused = true)]
    async fn exact_overload_retries_with_a_configured_short_capacity_wait() {
        let overload = "Our servers are currently overloaded. Please try again later.";
        let retry_body = [created(), text_delta("recovered"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let started = tokio::time::Instant::now();

        let out = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&capacity_failed("service_unavailable_error", overload)]),
            Some(
                reconnector
                    .with_capacity_retry(true)
                    .with_capacity_retry_max_wait(Duration::from_secs(45)),
            ),
            None,
            true,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::from_secs(45));
        assert!(out.contains("recovered"));
        assert!(!out.contains("capacity_retry_stopped"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_replays_after_empty_progress_with_explicit_capacity_code() {
        for (event, status, code) in [
            ("response.queued", "queued", "server_is_overloaded"),
            ("response.in_progress", "in_progress", "slow_down"),
        ] {
            let progress = empty_progress(event, status);
            let (progress_start, progress_end) = progress.split_at(progress.len() / 2);
            let rejected = sse(
                "error",
                json!({"type":"error","error":{"type":"service_unavailable_error","code":code,"message":"Temporarily unavailable"}}),
            );
            let retry_body = [
                created(),
                progress.clone(),
                text_delta("recovered"),
                completed(),
            ]
            .concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
            let first = ok_chunks(&[created().as_str(), progress_start, progress_end, &rejected]);

            let out = collect(create_resilient_responses_sse_stream_with_context(
                first,
                Some(reconnector),
                None,
                true,
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 1, "{event}");
            assert_eq!(out.matches("event: response.created").count(), 1);
            assert_eq!(
                out.matches(&progress).count(),
                2,
                "both progress blocks must be preserved byte for byte"
            );
            assert!(out.contains("recovered"));
            assert!(out.contains(&completed()));
            assert!(!out.contains(code));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_empty_progress_respects_the_configured_retry_budget() {
        let _metrics = retries::TestRetries::new(true);
        let progress = empty_progress("response.in_progress", "in_progress");
        let rejection = capacity_failed("server_is_overloaded", "Selected model is at capacity");
        let response = [created().as_str(), progress.as_str(), rejection.as_str()].concat();
        let (reconnector, calls) = scripted_reconnector(vec![
            Ok(streamed_response(&[&response])),
            Ok(streamed_response(&[&response])),
        ]);

        let out = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[&response]),
            Some(reconnector.with_max_retries(2)),
            None,
            true,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(out.matches(&progress).count(), 3);
        assert!(out.contains("capacity_retry_exhausted"));
        assert!(!out.contains("server_is_overloaded"));
        let metrics = retries::snapshot();
        assert_eq!(metrics.stream_scheduled, 2);
        assert_eq!(metrics.stream_dispatched, 2);
        assert_eq!(metrics.stream_exhausted, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_replay_stays_blocked_after_semantic_or_unverified_progress() {
        let valid_progress = empty_progress("response.in_progress", "in_progress");
        let rejection = capacity_failed("server_is_overloaded", "Selected model is at capacity");
        for prior in [
            text_delta("already visible"),
            sse(
                "response.reasoning_summary_text.delta",
                json!({"type":"response.reasoning_summary_text.delta","delta":"reasoning"}),
            ),
            sse(
                "response.output_item.added",
                json!({"type":"response.output_item.added","item":{"type":"function_call"}}),
            ),
            sse(
                "response.future_event",
                json!({"type":"response.future_event"}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.queued","response":{"id":"resp_1","status":"in_progress","output":[]}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":"resp_1","status":"queued","output":[]}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":" ","status":"in_progress","output":[]}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress"}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress","output":null}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress","output":[{"type":"message"}]}}),
            ),
            sse(
                "response.in_progress",
                json!({"type":"response.in_progress","response":{"id":"resp_1","status":"in_progress","output":[],"error":{"code":"invalid_request_error"}}}),
            ),
            "event: response.in_progress\ndata: invalid JSON\n\n".to_string(),
        ] {
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let first = ok_chunks(&[created().as_str(), &prior, &valid_progress, &rejection]);

            let out = collect(create_resilient_responses_sse_stream_with_context(
                first,
                Some(reconnector),
                None,
                true,
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 0, "{prior}");
            assert!(out.contains(&prior));
            assert!(out.contains(&valid_progress));
            assert!(out.contains(&rejection));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_progress_does_not_open_the_transport_replay_gate() {
        let progress = empty_progress("response.in_progress", "in_progress");
        for (first, error_code) in [
            (
                ok_chunks(&[created().as_str(), &progress]),
                "upstream_terminal_event_missing",
            ),
            (
                chunks_then_error(&[created().as_str(), &progress]),
                "stream_error",
            ),
        ] {
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let out = collect(create_resilient_responses_sse_stream_with_context(
                first,
                Some(reconnector),
                None,
                true,
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(out.contains(&progress));
            assert!(out.contains(error_code));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_preserves_original_failure_without_reconnector() {
        let rejection = capacity_failed("server_is_overloaded", "Selected model is at capacity");
        let out = collect(create_resilient_responses_sse_stream_with_context(
            ok_chunks(&[created().as_str(), &rejection]),
            None,
            None,
            true,
        ))
        .await;

        assert!(out.ends_with(&rejection));
        assert!(!out.contains("upstream_terminal_event_missing"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_failure_does_not_reconnect_after_semantic_output() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let first = ok_chunks(&[
            created().as_str(),
            text_delta("already visible").as_str(),
            capacity_failed("model_at_capacity", "Model is at capacity").as_str(),
        ]);

        let out = collect(create_resilient_responses_sse_stream_with_context(
            first,
            Some(reconnector),
            None,
            true,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("already visible"));
        assert!(out.contains("model_at_capacity"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_recovery_stops_on_transport_or_unclassified_http_failure() {
        for (label, rejected) in [
            ("tls", Err(ProxyError::ForwardFailed("redacted TLS failure".into()))),
            ("connect-timeout", Err(ProxyError::Timeout("redacted timeout".into()))),
            ("unclassified-429", Ok(ProxyResponse::buffered(
                http::StatusCode::TOO_MANY_REQUESTS,
                http::HeaderMap::new(),
                Bytes::new(),
            ))),
            ("unclassified-500", Ok(ProxyResponse::buffered(
                http::StatusCode::INTERNAL_SERVER_ERROR,
                http::HeaderMap::new(),
                Bytes::from_static(br#"{"error":{"type":"server_error","message":"transient application failure"}}"#),
            ))),
        ] {
            let recovered = [created(), text_delta("must-not-replay"), completed()].concat();
            let (reconnector, calls) = scripted_reconnector(vec![
                Ok(streamed_response(&[&recovered])), rejected,
            ]);
            let out = collect(create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[&created(), &capacity_failed("server_is_overloaded", "Model is at capacity")]),
                Some(reconnector.with_capacity_retry(true)), None, true,
            )).await;
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{label}: {out}");
            assert!(out.contains("capacity_retry_stopped"), "{label}: {out}");
            assert!(!out.contains("must-not-replay"), "{label}: {out}");
            assert!(!out.contains("redacted TLS failure"));
            assert!(!out.contains("redacted timeout"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_recovery_stops_when_reconnect_error_body_is_unreadable() {
        let mut gzip_headers = http::HeaderMap::new();
        gzip_headers.insert(http::header::CONTENT_ENCODING, "gzip".parse().unwrap());
        let unreadable = [
            (
                "timeout",
                ProxyResponse::streamed(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    stream::pending::<Result<Bytes, std::io::Error>>(),
                ),
            ),
            (
                "over-limit",
                ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from(vec![b'x'; 16 * 1024 + 1]),
                ),
            ),
            (
                "invalid-encoding",
                ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    gzip_headers,
                    Bytes::from_static(b"invalid gzip body"),
                ),
            ),
            (
                "invalid-utf8",
                ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(&[0xff]),
                ),
            ),
            (
                "body-read-error",
                ProxyResponse::streamed(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    stream::once(async { Err(std::io::Error::other("redacted body error")) }),
                ),
            ),
        ];
        for (label, rejected) in unreadable {
            let recovered = [created(), text_delta("must-not-replay"), completed()].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Ok(rejected)]);
            let out = collect(create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[
                    &created(),
                    &capacity_failed("server_is_overloaded", "Model is at capacity"),
                ]),
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
            ))
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{label}: {out}");
            assert!(out.contains("capacity_retry_stopped"), "{label}: {out}");
            assert!(!out.contains("must-not-replay"), "{label}: {out}");
            assert!(!out.contains("redacted body error"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_recovery_continues_only_for_readable_capacity_rejection() {
        for (body, expected_calls, should_recover) in [
            (Bytes::new(), 1, false),
            (
                Bytes::from_static(
                    br#"{"error":{"type":"overloaded_error","message":"Model is at capacity"}}"#,
                ),
                2,
                true,
            ),
        ] {
            let recovered = [created(), text_delta("capacity-recovered"), completed()].concat();
            let mut headers = http::HeaderMap::new();
            headers.insert(http::header::RETRY_AFTER, "0".parse().unwrap());
            let (reconnector, calls) = scripted_reconnector(vec![
                Ok(streamed_response(&[&recovered])),
                Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    headers,
                    body,
                )),
            ]);
            let out = collect(create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[
                    &created(),
                    &capacity_failed("server_is_overloaded", "Model is at capacity"),
                ]),
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
            ))
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
            assert_eq!(out.contains("capacity-recovered"), should_recover);
            assert_eq!(out.contains("capacity_retry_stopped"), !should_recover);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_recovery_preserves_permanent_reconnect_error_identity() {
        for (rejected, code) in [
            (
                Err(ProxyError::ResponsePending("redacted pending".into())),
                "response_pending",
            ),
            (
                Err(ProxyError::AuthError("redacted auth".into())),
                "authentication_error",
            ),
            (
                Ok(ProxyResponse::buffered(
                    http::StatusCode::TOO_MANY_REQUESTS,
                    http::HeaderMap::new(),
                    Bytes::from_static(br#"{"error":{"code":"insufficient_quota"}}"#),
                )),
                "insufficient_quota",
            ),
        ] {
            let recovered = [created(), text_delta("must-not-replay"), completed()].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), rejected]);
            let out = collect(create_resilient_responses_sse_stream_with_context(
                ok_chunks(&[
                    &created(),
                    &capacity_failed("server_is_overloaded", "Model is at capacity"),
                ]),
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
            ))
            .await;
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{code}: {out}");
            assert!(out.contains(code), "{code}: {out}");
            assert!(!out.contains("capacity_retry_stopped"));
            assert!(!out.contains("must-not-replay"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_failure_does_not_reconnect_when_disabled() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let first = ok_chunks(&[
            created().as_str(),
            capacity_failed("overloaded_error", "Our servers are currently overloaded").as_str(),
        ]);

        let out = collect(create_resilient_responses_sse_stream_with_context(
            first,
            Some(reconnector),
            None,
            false,
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("overloaded_error"));
    }

    #[tokio::test(start_paused = true)]
    async fn chat_to_responses_capacity_failure_reconnects_before_content() {
        let retry = concat!(
            "data: {\"id\":\"chat_2\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"id\":\"chat_2\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"content\":\"recovered chat\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (reconnector, calls) = scripted_reconnector(vec![
            Ok(streamed_response(&[retry])),
            Ok(ProxyResponse::buffered(
                http::StatusCode::SERVICE_UNAVAILABLE,
                http::HeaderMap::new(),
                Bytes::from_static(br#"{"error":{"type":"capacity_exceeded","message":"Currently experiencing high demand"}}"#),
            )),
        ]);
        let started_at = tokio::time::Instant::now();
        let initial = ok_chunks(&[
            "data: {\"id\":\"chat_1\",\"model\":\"qwen3.8\",\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "event: error\ndata: {\"error\":{\"type\":\"capacity_exceeded\",\"message\":\"Currently experiencing high demand\"}}\n\n",
        ]);
        let upstream = create_resilient_chat_sse_stream_with_context(
            initial,
            Some(reconnector.with_capacity_retry(true)),
            None,
        );
        let converted =
            super::super::streaming_codex_chat::create_responses_sse_stream_from_chat(upstream);
        let out = collect(converted).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            tokio::time::Instant::now() - started_at,
            capacity_retry_delay(1) + capacity_retry_delay(2),
            "Chat capacity failures must use five-minute exponential backoff"
        );
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("recovered chat"));
        assert!(!out.contains("capacity_exceeded"));
    }

    async fn assert_capacity_wait_survives_client_timeouts(
        protocol: DevWatchdogProtocol,
        scaffold_first: bool,
    ) {
        let overload = "Our servers are currently overloaded. Please try again later.";
        let (scaffold, _, _) = dev_watchdog_frames(protocol);
        let (failure, replay) = match protocol {
            DevWatchdogProtocol::Responses => (
                capacity_failed("service_unavailable_error", overload),
                [created(), text_delta("recovered-output"), completed()].concat(),
            ),
            DevWatchdogProtocol::Chat => (
                sse("error", json!({"error":{"type":"server_error","message":overload}})),
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered-output\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                ).into(),
            ),
            DevWatchdogProtocol::Anthropic => (
                sse("error", json!({"type":"error","error":{"type":"overloaded_error","message":overload}})),
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"redacted-message\",\"model\":\"redacted-model\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered-output\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                ).into(),
            ),
            DevWatchdogProtocol::Translated => unreachable!(),
        };
        let initial = if scaffold_first {
            ok_chunks(&[scaffold.as_str(), failure.as_str()])
        } else {
            ok_chunks(&[failure.as_str()])
        };
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[&replay]))]);
        let reconnector = reconnector.with_capacity_retry(true);
        // Match the real handler ordering, including conversion and the outer
        // first-byte/idle deadlines that a retry-only unit test cannot observe.
        let converted: ByteStream = match protocol {
            DevWatchdogProtocol::Responses => {
                Box::pin(create_resilient_responses_sse_stream_with_context(
                    initial,
                    Some(reconnector),
                    None,
                    true,
                ))
            }
            DevWatchdogProtocol::Chat => Box::pin(
                super::super::streaming_codex_chat::create_responses_sse_stream_from_chat(
                    create_resilient_chat_sse_stream_with_context(initial, Some(reconnector), None),
                ),
            ),
            DevWatchdogProtocol::Anthropic => {
                let upstream = create_resilient_anthropic_upstream_sse_stream(
                    initial,
                    Some(reconnector),
                    true,
                    None,
                );
                let converted = super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic(upstream);
                Box::pin(create_resilient_responses_sse_stream_with_context(
                    Box::pin(converted),
                    None,
                    None,
                    false,
                ))
            }
            DevWatchdogProtocol::Translated => unreachable!(),
        };
        let logged = crate::proxy::response_processor::create_logged_passthrough_stream(
            converted,
            "capacity-heartbeat-regression",
            None,
            crate::proxy::handler_context::StreamingTimeoutConfig {
                first_byte_timeout: 60,
                idle_timeout: 120,
            },
            None,
        );
        let started_at = tokio::time::Instant::now();
        futures::pin_mut!(logged);
        let mut out = String::new();
        while let Some(chunk) = logged.next().await {
            let chunk = chunk
                .expect("planned capacity backoff must survive the client-facing timeout wrapper");
            out.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            tokio::time::Instant::now() - started_at,
            if matches!(protocol, DevWatchdogProtocol::Responses) {
                Duration::from_secs(239)
            } else {
                capacity_retry_delay(1)
            }
        );
        assert!(
            out.contains("recovered-output"),
            "missing recovery output: {out}"
        );
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("event: response.completed"));
        assert!(!out.contains("event: response.failed"));
        assert!(
            out.matches(": ping").count() >= 23,
            "retry heartbeats were lost: {out}"
        );
        if !scaffold_first {
            assert!(
                out.starts_with(": ping"),
                "only a comment may precede the recovered lifecycle: {out}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_capacity_wait_survives_first_byte_timeout_without_created() {
        assert_capacity_wait_survives_client_timeouts(DevWatchdogProtocol::Responses, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn chat_capacity_wait_survives_first_byte_timeout_without_role() {
        assert_capacity_wait_survives_client_timeouts(DevWatchdogProtocol::Chat, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn chat_capacity_wait_survives_idle_timeout_after_role() {
        assert_capacity_wait_survives_client_timeouts(DevWatchdogProtocol::Chat, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_capacity_wait_survives_first_byte_timeout_without_start() {
        assert_capacity_wait_survives_client_timeouts(DevWatchdogProtocol::Anthropic, false).await;
    }

    fn reconnect_test_stream(
        protocol: DevWatchdogProtocol,
        initial: ByteStream,
        reconnector: StreamReconnector,
    ) -> ByteStream {
        match protocol {
            DevWatchdogProtocol::Responses => {
                Box::pin(create_resilient_responses_sse_stream_with_context(
                    initial,
                    Some(reconnector),
                    None,
                    true,
                ))
            }
            DevWatchdogProtocol::Chat => Box::pin(create_resilient_chat_sse_stream_with_context(
                initial,
                Some(reconnector),
                None,
            )),
            DevWatchdogProtocol::Anthropic => {
                Box::pin(create_resilient_anthropic_upstream_sse_stream(
                    initial,
                    Some(reconnector),
                    true,
                    None,
                ))
            }
            DevWatchdogProtocol::Translated => Box::pin(
                create_resilient_anthropic_sse_stream_from_responses(initial, Some(reconnector)),
            ),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upstream_idle_reaches_retry_before_the_downstream_timeout() {
        use crate::proxy::{
            handler_context::StreamingTimeoutConfig,
            response_processor::create_logged_passthrough_stream,
        };

        let idle_timeout = Duration::from_secs(2);
        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Chat,
            DevWatchdogProtocol::Anthropic,
        ] {
            let (scaffold, text, terminal) = dev_watchdog_frames(protocol);
            for (head, tail, expect_replay) in [
                (scaffold.as_str(), "", true),
                (": upstream comment\n\n", "", true),
                ("", text.as_str(), false),
                (scaffold.as_str(), "data: {", false),
            ] {
                let initial = Box::pin(ok_chunks(&[head, tail]).chain(stream::pending()));
                let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[
                    &scaffold, &text, &terminal,
                ]))]);
                let upstream = reconnect_test_stream(
                    protocol,
                    initial,
                    reconnector.with_upstream_idle_timeout(idle_timeout),
                );
                let logged = create_logged_passthrough_stream(
                    upstream,
                    "upstream-idle-regression",
                    None,
                    StreamingTimeoutConfig {
                        first_byte_timeout: 1,
                        idle_timeout: idle_timeout.as_secs(),
                    },
                    None,
                );
                let started = tokio::time::Instant::now();
                let chunks: Vec<_> =
                    tokio::time::timeout(Duration::from_secs(310), logged.take(1000).collect())
                        .await
                        .unwrap();
                assert!(chunks.len() < 1000, "{protocol:?} sent too many heartbeats");
                assert!(started.elapsed() >= UPSTREAM_SILENCE_KEEPALIVE_LIMIT + idle_timeout);
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    u32::from(expect_replay),
                    "{protocol:?}"
                );
                assert_eq!(
                    chunks
                        .iter()
                        .flatten()
                        .any(|chunk| chunk.as_ref() == terminal.as_bytes()),
                    expect_replay,
                    "{protocol:?}"
                );
                if expect_replay {
                    assert!(chunks.iter().all(Result::is_ok), "{protocol:?}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upstream_event_restarts_keepalives_after_the_grace_period() {
        let first = Bytes::from_static(b"event: fixture\ndata: {}\n\n");
        let late = first.clone();
        let delay = UPSTREAM_SILENCE_KEEPALIVE_LIMIT + KEEPALIVE_INTERVAL;
        let mut stream: ByteStream = Box::pin(
            stream::once(async move {
                tokio::time::sleep(delay).await;
                Ok(first)
            })
            .chain(stream::pending()),
        );
        let mut idle = UpstreamSseIdle::new(None);
        let started = tokio::time::Instant::now();
        let expected_heartbeats =
            UPSTREAM_SILENCE_KEEPALIVE_LIMIT.as_secs() / KEEPALIVE_INTERVAL.as_secs();
        for _ in 0..expected_heartbeats {
            assert!(matches!(
                idle.read(&mut stream, true).await,
                UpstreamRead::Keepalive
            ));
        }
        assert!(matches!(idle.read(&mut stream, true).await,
            UpstreamRead::Item(Some(Ok(bytes))) if bytes == late));
        assert_eq!(started.elapsed(), delay);
        let next = tokio::time::timeout(2 * KEEPALIVE_INTERVAL, idle.read(&mut stream, true)).await;
        assert!(matches!(next, Ok(UpstreamRead::Keepalive)));
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_error_with_output_never_dispatches_another_request() {
        let error = json!({"code":"overloaded_error","message":"Model is at capacity"});
        let responses = sse(
            "response.failed",
            json!({"type":"response.failed","response":{
                "status":"failed","error":error,"output":[{"type":"message"}],
                "usage":{"input_tokens":5,"output_tokens":1}
            }}),
        );
        let chat = sse(
            "error",
            json!({"error":error,"choices":[{"delta":{"content":"fixture output"}}]}),
        );
        let anthropic = sse(
            "error",
            json!({"type":"error","error":error,"message":{
                "content":[{"type":"text","text":"fixture output"}]
            }}),
        );

        for (protocol, frame) in [
            (DevWatchdogProtocol::Responses, responses),
            (DevWatchdogProtocol::Chat, chat),
            (DevWatchdogProtocol::Anthropic, anthropic),
        ] {
            for chunk_size in [1, frame.len()] {
                let chunks = frame
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect::<Vec<_>>();
                let (reconnector, calls) = scripted_reconnector(Vec::new());
                NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
                let output = collect(reconnect_test_stream(
                    protocol,
                    Box::pin(stream::iter(chunks)),
                    reconnector.with_capacity_retry(true),
                ))
                .await;

                assert_eq!(calls.load(Ordering::SeqCst), 0, "{output}");
                assert!(!output.contains(": ping"), "{output}");
                if matches!(protocol, DevWatchdogProtocol::Chat) {
                    assert_eq!(output, frame);
                } else {
                    assert!(output.contains("response_pending"), "{output}");
                    assert!(output.contains(r#""retryable":false"#), "{output}");
                    if matches!(protocol, DevWatchdogProtocol::Responses) {
                        assert!(output.contains(r#""input_tokens":5"#), "{output}");
                    }
                }
                NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 1));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_chat_capacity_error_with_output_vetoes_desktop_continuation() {
        let frame = sse(
            "error",
            json!({
                "error":{"code":"overloaded_error","message":"Model is at capacity"},
                "choices":[{"delta":{"content":"fixture output"}}]
            }),
        );
        for enabled in [false, true] {
            let (reconnector, calls) = scripted_reconnector(Vec::new());
            let (reconnector, _) = StreamReconnector::for_codex_chat_responses(
                enabled.then_some(reconnector.with_capacity_retry(true)),
            );
            let chat_stream = create_resilient_chat_sse_stream_with_context(
                ok_chunks(&[&frame]),
                reconnector,
                None,
            );
            let output = collect(
                super::super::streaming_codex_chat::create_responses_sse_stream_from_chat(
                    chat_stream,
                ),
            )
            .await;
            let failure = output
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
                .expect("expected a terminal Responses frame");
            assert_eq!(
                terminal_continuation_exclusion("response.failed", &failure)
                    .map(TerminalContinuationExclusion::code),
                Some("response_pending"),
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_recovery_stops_on_ambiguous_reconnect_for_every_upstream_protocol() {
        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Chat,
            DevWatchdogProtocol::Anthropic,
        ] {
            for (label, rejected, expected) in [
                ("transport", Err(ProxyError::ForwardFailed("redacted transport failure".into())), "capacity_retry_stopped"),
                ("timeout", Err(ProxyError::Timeout("redacted reconnect timeout".into())), "capacity_retry_stopped"),
                ("unclassified-http", Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(br#"{"error":{"type":"server_error","message":"transient application failure"}}"#),
                )), "capacity_retry_stopped"),
                ("bodyless-http", Ok(ProxyResponse::buffered(
                    http::StatusCode::BAD_GATEWAY,
                    http::HeaderMap::new(),
                    Bytes::new(),
                )), "capacity_retry_stopped"),
                ("http-capacity-with-output", Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(br#"{"status":"in_progress","output":[{"type":"message"}],"error":{"code":"model_at_capacity"}}"#),
                )), "response_pending"),
            ] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let capacity = match protocol {
                    DevWatchdogProtocol::Responses => capacity_failed("model_at_capacity", "Model is at capacity"),
                    DevWatchdogProtocol::Chat => sse("error", json!({"error":{"type":"model_at_capacity","message":"Model is at capacity"}})),
                    DevWatchdogProtocol::Anthropic => sse("error", json!({"type":"error","error":{"type":"overloaded_error","message":"Model is at capacity"}})),
                    DevWatchdogProtocol::Translated => unreachable!(),
                };
                let (reconnector, calls) = scripted_reconnector(vec![
                    Ok(streamed_response(&[&recovered])), rejected,
                ]);
                let out = collect(reconnect_test_stream(
                    protocol,
                    ok_chunks(&[&head, &capacity]),
                    reconnector.with_capacity_retry(true),
                )).await;

                assert_eq!(calls.load(Ordering::SeqCst), 1, "{protocol:?}/{label}: {out}");
                assert!(out.contains(expected), "{protocol:?}/{label}: {out}");
                assert!(out.contains("\"retryable\":false"), "{protocol:?}/{label} lost its no-replay guard: {out}");
                assert!(!out.contains("redacted-output"), "{protocol:?}/{label}: {out}");
                assert!(!out.contains("redacted transport failure"));
                assert!(!out.contains("redacted reconnect timeout"));
            }
        }
    }

    #[test]
    fn raw_sse_splitter_preserves_earliest_mixed_line_ending_boundary() {
        let first = "event: response.created\r\ndata: {\"type\":\"response.created\",\"response\":{}}\r\n\r\n";
        let second = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"redacted-output\"}\n\n";
        let chunk = [first, second].concat();
        let mut input = chunk.as_bytes();
        let mut frames = BoundedSseFrames::default();

        assert!(
            matches!(frames.read(&mut input), Some(SseFrame::Complete(frame)) if frame.as_ref() == first.as_bytes())
        );
        assert!(
            matches!(frames.read(&mut input), Some(SseFrame::Complete(frame)) if frame.as_ref() == second.as_bytes())
        );
        assert!(frames.read(&mut input).is_none());
        assert!(frames.take_pending().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_unterminated_event_stops_raw_sse_streams_without_replay() {
        let padding = Bytes::from(vec![b'x'; crate::proxy::sse::MAX_SSE_FRAME_BYTES]);
        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Chat,
            DevWatchdogProtocol::Anthropic,
        ] {
            let (scaffold, _, _) = dev_watchdog_frames(protocol);
            let upstream = stream::iter([
                Ok(Bytes::from(scaffold.clone())),
                Ok(padding.clone()),
                Ok(Bytes::from_static(b"x")),
            ])
            .chain(stream::pending());
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let mut downstream = dev_watchdog_stream(protocol, Box::pin(upstream), reconnector);
            assert_eq!(downstream.next().await.unwrap().unwrap(), scaffold);
            let terminal = tokio::time::timeout(Duration::from_secs(1), downstream.next())
                .await
                .expect("oversized frame must stop without waiting for a delimiter or EOF")
                .unwrap()
                .unwrap();
            let mut input = terminal.as_ref();
            let Some(SseFrame::Complete(frame)) = BoundedSseFrames::default().read(&mut input)
            else {
                panic!("expected the oversized frame error event");
            };
            let payload = raw_responses_sse_payload(&frame).unwrap();
            let error = payload
                .pointer("/response/error")
                .or_else(|| payload.get("error"))
                .unwrap();
            assert_eq!(error["code"], "upstream_sse_frame_too_large");
            assert_eq!(error["retryable"], false);
            assert!(downstream.next().await.is_none());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mixed_line_ending_semantic_frames_never_replay() {
        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Anthropic,
        ] {
            let (head, text, terminal) = dev_watchdog_frames(protocol);
            let recovered = [head.clone(), text.clone(), terminal].concat();
            let first_chunk = [head.replace('\n', "\r\n"), text].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
            let mut stream = reconnect_test_stream(
                protocol,
                chunks_then_error(&[&first_chunk]),
                reconnector.with_capacity_retry(true),
            );
            let mut out = String::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                    Err(_) => break,
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{protocol:?} replayed mixed-line-ending output: {out}"
            );
            assert_eq!(
                out.matches("redacted-output").count(),
                1,
                "{protocol:?}: {out}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_unverified_created_frames_never_replay() {
        for frame in [
            "event: response.created\ndata: not-json\n\n".to_string(),
            sse(
                "response.created",
                json!({"type":"response.output_text.delta","delta":"redacted-output"}),
            ),
            sse(
                "response.created",
                json!({"type":"response.created","unexpected":"redacted-output"}),
            ),
        ] {
            let recovered = [created(), text_delta("must-not-replay"), completed()].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
            let out = collect(create_resilient_responses_sse_stream(
                chunks_then_error(&[&frame]),
                Some(reconnector),
            ))
            .await;
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "replayed unverified created frame: {frame}"
            );
            assert!(out.contains(&frame));
            assert!(!out.contains("must-not-replay"));
        }
    }

    #[test]
    fn generated_capacity_disabled_errors_preserve_independent_continuation_policy() {
        for terminal_code in [
            "overloaded_error",
            "capacity_retry_stopped",
            "authentication_error",
        ] {
            let terminal = ReconnectTerminal::new(terminal_code);
            for wire in [terminal.native(None), terminal.chat(), terminal.anthropic()] {
                let mut input = wire.as_ref();
                let Some(SseFrame::Complete(block)) = BoundedSseFrames::default().read(&mut input)
                else {
                    panic!("expected the reconnect terminal frame");
                };
                let payload = raw_responses_sse_payload(&block).unwrap();
                let error = payload
                    .pointer("/response/error")
                    .or_else(|| payload.get("error"))
                    .unwrap();
                if terminal_code == "overloaded_error" {
                    assert!(error.get("retryable").is_none(), "safe replay disabled must not prohibit independent continuation: {payload}");
                    assert!(permanent_reconnect_payload(&payload).is_none());
                    assert!(is_capacity_error_payload(&payload, None));
                } else {
                    assert_eq!(
                        error.get("retryable"),
                        Some(&json!(false)),
                        "permanent/ambiguous outcomes must stop both recovery paths: {payload}"
                    );
                    assert!(!is_capacity_error_payload(&payload, None));
                }
            }
        }
    }

    #[test]
    fn native_error_normalization_preserves_explicit_retry_refusal() {
        for payload in [
            json!({"type":"error","error":{"code":"server_error","message":"redacted rejection","retryable":false}}),
            json!({"type":"error","retryable":false,"error":{"code":"server_error","message":"redacted rejection"}}),
            json!({"type":"error","retryable":false,"error":{"code":"server_error","message":"redacted rejection","retryable":true}}),
            json!({"type":"error","response":{"error":{"code":"server_error","message":"redacted rejection","retryable":false}}}),
            json!({"type":"error","response":{"error":{"code":"server_error","message":"redacted rejection","retryable":true}},"error":{"retryable":false}}),
            json!({"type":"error","response":{"error":{"code":"server_error","message":"redacted rejection","retryable":true}},"error":{"message":"Do not retry this request."}}),
        ] {
            let block = Bytes::from(sse("error", payload));
            let (event, payload) = raw_responses_sse_event_and_payload(&block);
            let out =
                native_responses_client_failure(block, event.as_deref(), payload.as_ref(), None);
            let normalized = raw_responses_sse_payload(&out).unwrap();
            assert_eq!(
                normalized.pointer("/response/error/retryable"),
                Some(&json!(false))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_data_only_semantic_frames_never_replay() {
        let delta = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"redacted-output"}});
        let tool = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"redacted-tool","name":"read_file","input":{}}});
        for semantic in [
            format!(
                "data: {}\n\n",
                serde_json::to_string_pretty(&delta)
                    .unwrap()
                    .replace('\n', "\ndata: ")
            ),
            format!("event: message_start\ndata: {tool}\n\n"),
            "data: {\"unexpected\":\"redacted-output\"}\n\n".to_string(),
            format!("data: {delta}\n\n"),
            format!("data: {tool}\n\n"),
        ] {
            let (head, text, terminal) = dev_watchdog_frames(DevWatchdogProtocol::Anthropic);
            let recovered = [head.clone(), text, terminal].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
            let mut stream = reconnect_test_stream(
                DevWatchdogProtocol::Anthropic,
                chunks_then_error(&[&head, &semantic]),
                reconnector.with_capacity_retry(true),
            );
            let mut out = String::new();
            let mut transport_error_forwarded = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                    Err(_) => {
                        transport_error_forwarded = true;
                        break;
                    }
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "replayed data-only Anthropic semantic output: {semantic}"
            );
            assert!(out.contains(&semantic));
            assert!(
                transport_error_forwarded,
                "the downstream converter must receive the actual transport failure"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cold_reconnect_pending_body_survives_client_idle_timeout() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            let (head, text, terminal) = dev_watchdog_frames(protocol);
            let recovered = [head, text, terminal].concat();
            let pending_body = ProxyResponse::streamed(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                async_stream::stream! {
                    tokio::time::sleep(Duration::from_secs(130)).await;
                    yield Ok::<Bytes, std::io::Error>(Bytes::from(recovered));
                },
            );
            let (mut reconnector, calls) = scripted_reconnector(vec![Ok(pending_body)]);
            reconnector.first_byte_timeout = Duration::from_secs(300);
            let stream = reconnect_test_stream(protocol, chunks_then_error(&[]), reconnector);
            let logged = crate::proxy::response_processor::create_logged_passthrough_stream(
                stream,
                "cold-reconnect-body-heartbeat-regression",
                None,
                crate::proxy::handler_context::StreamingTimeoutConfig {
                    first_byte_timeout: 60,
                    idle_timeout: 120,
                },
                None,
            );
            futures::pin_mut!(logged);
            let mut out = String::new();
            while let Some(chunk) = logged.next().await {
                let chunk = chunk
                    .expect("a permitted cold reconnect must stay alive while its body is pending");
                out.push_str(&String::from_utf8_lossy(&chunk));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{protocol:?}");
            assert!(out.contains("redacted-output"), "{protocol:?}: {out}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_reconnect_local_errors_stop_before_another_request() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            for pending in [false, true] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let failure = if pending {
                    ProxyError::ResponsePending("redacted unknown outcome".to_string())
                } else {
                    ProxyError::AuthError("redacted authentication failure".to_string())
                };
                let (reconnector, calls) =
                    scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Err(failure)]);
                let out = collect(reconnect_test_stream(
                    protocol,
                    chunks_then_error(&[&head]),
                    reconnector.with_capacity_retry(true),
                ))
                .await;
                let code = if pending {
                    "response_pending"
                } else {
                    "authentication_error"
                };
                assert_eq!(calls.load(Ordering::SeqCst), 1, "{protocol:?}: {code}");
                assert!(out.contains(code), "{protocol:?} lost {code}: {out}");
                assert!(!out.contains("redacted-output"));
                assert!(!out.contains("redacted authentication failure"));
                assert!(!out.contains("redacted unknown outcome"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn comment_prefixed_semantic_frames_never_replay() {
        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Chat,
            DevWatchdogProtocol::Anthropic,
        ] {
            let (head, text, terminal) = dev_watchdog_frames(protocol);
            // A comment line can legally share an SSE block with event/data.
            let semantic = format!(": keepalive\n{text}");
            let recovered = [head.clone(), text, terminal].concat();
            let (reconnector, calls) =
                scripted_reconnector(vec![Ok(streamed_response(&[&recovered]))]);
            let mut stream = reconnect_test_stream(
                protocol,
                chunks_then_error(&[&head, &semantic]),
                reconnector.with_capacity_retry(true),
            );
            let mut out = String::new();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                    Err(_) => break,
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{protocol:?} replayed semantic output hidden behind a comment"
            );
            assert!(out.contains("redacted-output"), "{protocol:?}: {out}");
        }
    }

    #[test]
    fn comment_only_classifier_requires_every_nonempty_line_to_be_a_comment() {
        assert!(raw_sse_block_is_comment(b": one\n: two\n\n"));
        assert!(!raw_sse_block_is_comment(
            b": ping\ndata: {\"unknown\":\"payload\"}\n\n"
        ));
        assert!(!raw_sse_block_is_comment(b"\n\n"));
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_reconnect_http_errors_stop_before_another_request() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            for (status, kind, expected) in [
                (
                    http::StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "invalid_request_error",
                ),
                (
                    http::StatusCode::UNAUTHORIZED,
                    "invalid_api_key",
                    "authentication_error",
                ),
                (
                    http::StatusCode::FORBIDDEN,
                    "permission_denied",
                    "permission_denied",
                ),
                (
                    http::StatusCode::TOO_MANY_REQUESTS,
                    "insufficient_quota",
                    "insufficient_quota",
                ),
                (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    "token_expired",
                    "authentication_error",
                ),
                (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    "content_filter",
                    "invalid_request_error",
                ),
                (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    "policy_violation",
                    "permission_denied",
                ),
            ] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let rejected = ProxyResponse::buffered(
                    status,
                    http::HeaderMap::new(),
                    Bytes::from(json!({"error":{"type":"server_error","code":kind,"message":"redacted rejection"}}).to_string()),
                );
                let (reconnector, calls) =
                    scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Ok(rejected)]);
                let out = collect(reconnect_test_stream(
                    protocol,
                    chunks_then_error(&[&head]),
                    reconnector.with_capacity_retry(true),
                ))
                .await;
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "{protocol:?} must stop after permanent HTTP {status}"
                );
                assert!(
                    out.contains(expected),
                    "{protocol:?} discarded the actionable rejection: {out}"
                );
                assert!(
                    !out.contains("redacted-output"),
                    "{protocol:?} issued a new request after a permanent rejection"
                );
                assert!(!out.contains("retries_exhausted"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn plaintext_permanent_reconnect_http_errors_stop_before_another_request() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            for (status, message, expected) in [
                (
                    http::StatusCode::TOO_MANY_REQUESTS,
                    "Daily quota limit reached",
                    "insufficient_quota",
                ),
                (
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "Daily usage limit reached; please try again later",
                    "insufficient_quota",
                ),
                (
                    http::StatusCode::INTERNAL_SERVER_ERROR,
                    "Token expired; sign in again",
                    "authentication_error",
                ),
                (
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "Permission denied",
                    "permission_denied",
                ),
            ] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let rejected =
                    ProxyResponse::buffered(status, http::HeaderMap::new(), Bytes::from(message));
                let (reconnector, calls) =
                    scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Ok(rejected)]);
                let out = collect(reconnect_test_stream(
                    protocol,
                    chunks_then_error(&[&head]),
                    reconnector.with_capacity_retry(true),
                ))
                .await;
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "{protocol:?} must stop after plaintext permanent HTTP {status}"
                );
                assert!(
                    out.contains(expected),
                    "{protocol:?} discarded the actionable rejection: {out}"
                );
                assert!(
                    !out.contains("redacted-output"),
                    "{protocol:?} issued a new request after a plaintext permanent rejection"
                );
                assert!(!out.contains("retries_exhausted"));
            }
        }
    }

    #[test]
    fn plaintext_permanent_reconnect_transport_errors_are_terminal() {
        for status in [429, 503] {
            for (message, expected) in [
                ("Daily quota exhausted", "insufficient_quota"),
                ("Billing payment required", "insufficient_quota"),
                ("Token expired", "authentication_error"),
                ("Permission denied", "permission_denied"),
            ] {
                let failure = ReconnectFailure::from_error(
                    &ProxyError::UpstreamError {
                        status,
                        body: Some(message.to_string()),
                    },
                    true,
                );
                assert_eq!(
                    failure.terminal.map(|terminal| terminal.code),
                    Some(expected)
                );
            }
        }
        for message in [
            "Our servers are currently overloaded. Please try again later.",
            "Connection reset before completion",
            "HTTP 429, retry later",
        ] {
            let failure = ReconnectFailure::from_error(
                &ProxyError::UpstreamError {
                    status: 503,
                    body: Some(message.to_string()),
                },
                true,
            );
            assert!(failure.terminal.is_none());
        }
    }

    #[tokio::test]
    async fn temporary_usage_reconnect_failures_obey_capacity_setting_for_json_and_plaintext() {
        for body in [
            "Usage limit reached. Please try again later.".to_string(),
            json!({"error": {"type": "usage_limit_reached", "message": "Please try again later."}})
                .to_string(),
        ] {
            for capacity_enabled in [false, true] {
                let error = ProxyError::UpstreamError {
                    status: 429,
                    body: Some(body.clone()),
                };
                let from_error = ReconnectFailure::from_error(&error, capacity_enabled);
                let from_response = ReconnectFailure::from_response(
                    ProxyResponse::buffered(
                        http::StatusCode::TOO_MANY_REQUESTS,
                        http::HeaderMap::new(),
                        Bytes::from(body.clone()),
                    ),
                    capacity_enabled,
                )
                .await;
                for failure in [from_error, from_response] {
                    assert_eq!(failure.capacity_retryable, capacity_enabled, "{body}");
                    assert_eq!(failure.long_wait_capacity, capacity_enabled, "{body}");
                    assert_eq!(failure.terminal.is_none(), capacity_enabled, "{body}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_transport_reconnect_applies_capacity_policy_to_confirmed_http_rejection() {
        const SHORT_CAPACITY: &[u8] =
            br#"{"error":{"type":"overloaded_error","message":"Model is at capacity"}}"#;
        const LONG_CAPACITY: &[u8] = br#"{"error":{"code":"gateway_concurrency_limit"}}"#;

        for protocol in [
            DevWatchdogProtocol::Responses,
            DevWatchdogProtocol::Chat,
            DevWatchdogProtocol::Anthropic,
        ] {
            for (body, retry_after, capacity_cap, should_replay) in [
                (SHORT_CAPACITY, 3, 5, true),
                (SHORT_CAPACITY, 6, 5, false),
                (LONG_CAPACITY, 6, 5, false),
                (LONG_CAPACITY, 240, 0, false),
            ] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::RETRY_AFTER,
                    retry_after.to_string().parse().unwrap(),
                );
                let rejection = ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    headers,
                    Bytes::from_static(body),
                );
                let (reconnector, calls) =
                    scripted_reconnector(vec![Ok(streamed_response(&[&recovered])), Ok(rejection)]);
                let reconnector = Some(
                    reconnector
                        .with_capacity_retry(true)
                        .with_capacity_retry_max_wait(Duration::from_secs(capacity_cap))
                        .with_max_retries(2),
                );
                let (reconnector, window) = match protocol {
                    DevWatchdogProtocol::Responses => (reconnector, None),
                    DevWatchdogProtocol::Chat => {
                        StreamReconnector::for_codex_chat_responses(reconnector)
                    }
                    DevWatchdogProtocol::Anthropic => {
                        StreamReconnector::for_codex_responses(reconnector)
                    }
                    DevWatchdogProtocol::Translated => unreachable!(),
                };
                if let Some(window) = window {
                    window.start();
                }
                let started = tokio::time::Instant::now();
                let out = collect(reconnect_test_stream(
                    protocol,
                    chunks_then_error(&[&head]),
                    reconnector.unwrap(),
                ))
                .await;

                let expected_elapsed = backoff_delay(1)
                    + Duration::from_secs(if should_replay { retry_after } else { 0 });
                assert_eq!(
                    started.elapsed(),
                    expected_elapsed,
                    "{protocol:?}/{retry_after}"
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    if should_replay { 2 } else { 1 },
                    "{protocol:?}/{retry_after}"
                );
                assert_eq!(
                    out.contains("redacted-output"),
                    should_replay,
                    "{protocol:?}/{retry_after}: {out}"
                );
                let rejected_code = if body == LONG_CAPACITY {
                    "gateway_concurrency_limit"
                } else {
                    "overloaded_error"
                };
                assert_eq!(
                    out.contains(rejected_code),
                    !should_replay,
                    "{protocol:?}/{retry_after}: {out}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verified_replay_transport_drop_uses_transport_backoff() {
        let capacity_cap = Duration::from_secs(45);
        let overload = "Our servers are currently overloaded. Please try again later.";
        let upstream_error =
            json!({"type":"error","error":{"code":"overloaded_error","message":overload}});
        for (protocol, failure) in [
            (
                DevWatchdogProtocol::Responses,
                capacity_failed("service_unavailable_error", overload),
            ),
            (
                DevWatchdogProtocol::Chat,
                sse("error", upstream_error.clone()),
            ),
            (DevWatchdogProtocol::Anthropic, sse("error", upstream_error)),
        ] {
            let (scaffold, text, terminal) = dev_watchdog_frames(protocol);
            let (reconnector, calls) = scripted_reconnector(vec![
                Ok(streamed_response(&[&scaffold, &text, &terminal])),
                Ok(streamed_response(&[&scaffold])),
            ]);
            let started = tokio::time::Instant::now();
            let output = collect(reconnect_test_stream(
                protocol,
                ok_chunks(&[&scaffold, &failure]),
                reconnector
                    .with_capacity_retry(true)
                    .with_capacity_retry_max_wait(capacity_cap)
                    .with_max_retries(2),
            ))
            .await;
            assert_eq!(
                started.elapsed(),
                capacity_cap + backoff_delay(2),
                "{protocol:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2, "{protocol:?}");
            assert!(output.contains("redacted-output"), "{protocol:?}: {output}");
            assert!(output.ends_with(&terminal), "{protocol:?}: {output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_http_retry_after_is_honored_and_capped() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            for (requested, expected_wait) in [(7, 7), (999_999, 60)] {
                let (head, text, terminal) = dev_watchdog_frames(protocol);
                let recovered = [head.clone(), text, terminal].concat();
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::RETRY_AFTER,
                    requested.to_string().parse().unwrap(),
                );
                let unavailable = ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    headers,
                    Bytes::from_static(
                        br#"{"error":{"type":"server_error","message":"temporarily unavailable"}}"#,
                    ),
                );
                let (reconnector, calls) = scripted_reconnector(vec![
                    Ok(streamed_response(&[&recovered])),
                    Ok(unavailable),
                ]);
                let started_at = tokio::time::Instant::now();
                let out = collect(reconnect_test_stream(
                    protocol,
                    chunks_then_error(&[&head]),
                    reconnector.with_capacity_retry(true),
                ))
                .await;
                assert_eq!(calls.load(Ordering::SeqCst), 2, "{protocol:?}");
                assert_eq!(
                    tokio::time::Instant::now() - started_at,
                    backoff_delay(1) + Duration::from_secs(expected_wait),
                    "{protocol:?} ignored or failed to cap Retry-After {requested}",
                );
                assert!(
                    out.contains("redacted-output"),
                    "{protocol:?} did not recover: {out}"
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_reconnects_outlive_both_the_attempt_limit_and_wait_budget() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            let (head, text, terminal) = dev_watchdog_frames(protocol);
            let recovered = [head.clone(), text, terminal].concat();
            let mut script = vec![Ok(streamed_response(&[&recovered]))];
            for _ in 0..5 {
                let mut headers = http::HeaderMap::new();
                headers.insert(http::header::RETRY_AFTER, "60".parse().unwrap());
                script.push(Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    headers,
                    Bytes::new(),
                )));
            }
            let (reconnector, calls) = scripted_reconnector(script);
            let started_at = tokio::time::Instant::now();
            let out = collect(reconnect_test_stream(
                protocol,
                chunks_then_error(&[&head]),
                reconnector.with_unlimited_reconnects(|| true),
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 6, "{protocol:?}");
            assert_eq!(
                started_at.elapsed(),
                Duration::from_secs(300) + backoff_delay(1)
            );
            assert!(out.contains("redacted-output"), "{protocol:?}: {out}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disabling_unlimited_during_backoff_does_not_dispatch_an_extra_request() {
        use std::sync::atomic::AtomicBool;

        let enabled = Arc::new(AtomicBool::new(true));
        let setting = enabled.clone();
        let (reconnector, calls) = scripted_reconnector(vec![Err(ProxyError::ForwardFailed(
            "redacted reconnect failure".into(),
        ))]);
        let mut stream = reconnect_test_stream(
            DevWatchdogProtocol::Responses,
            chunks_then_error(&[]),
            reconnector
                .with_max_retries(1)
                .with_unlimited_reconnects(move || setting.load(Ordering::SeqCst)),
        );
        // The second cold heartbeat occurs before the second send starts.
        assert!(stream.next().await.is_some());
        assert!(stream.next().await.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        enabled.store(false, Ordering::SeqCst);
        assert!(collect(stream).await.contains("stream_error"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_header_timeout_is_terminal_even_with_unlimited_reconnects() {
        let calls = Arc::new(AtomicU32::new(0));
        let factory_calls = calls.clone();
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                assert_eq!(factory_calls.fetch_add(1, Ordering::SeqCst), 0);
                // The send may have happened, but no headers ever arrive.
                Box::pin(std::future::pending())
            }),
            Duration::from_secs(1),
        )
        .with_unlimited_reconnects(|| true);
        let out = collect(reconnect_test_stream(
            DevWatchdogProtocol::Responses,
            chunks_then_error(&[]),
            reconnector,
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("response_pending"), "{out}");
        assert!(out.contains("\"retryable\":false"), "{out}");
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_http_retry_after_respects_total_wait_budget() {
        for protocol in DEV_WATCHDOG_PROTOCOLS {
            let (head, text, terminal) = dev_watchdog_frames(protocol);
            let recovered = [head.clone(), text, terminal].concat();
            let mut script = vec![Ok(streamed_response(&[&recovered]))];
            for _ in 0..4 {
                let mut headers = http::HeaderMap::new();
                headers.insert(http::header::RETRY_AFTER, "999999".parse().unwrap());
                script.push(Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    headers,
                    Bytes::new(),
                )));
            }
            let (reconnector, calls) = scripted_reconnector(script);
            let started_at = tokio::time::Instant::now();
            let mut stream = reconnect_test_stream(
                protocol,
                chunks_then_error(&[&head]),
                reconnector.with_capacity_retry(true),
            );
            let mut out = String::new();
            let mut transport_error_forwarded = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                    Err(_) => {
                        transport_error_forwarded = true;
                        break;
                    }
                }
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                4,
                "{protocol:?} continued after its total wait budget"
            );
            assert_eq!(
                tokio::time::Instant::now() - started_at,
                Duration::from_secs(180),
                "{protocol:?}"
            );
            assert!(
                !out.contains("redacted-output"),
                "{protocol:?} exceeded the wait budget"
            );
            if matches!(protocol, DevWatchdogProtocol::Anthropic) {
                assert!(
                    transport_error_forwarded,
                    "raw Anthropic must forward its exhausted transport failure"
                );
            }
        }
    }

    #[test]
    fn capacity_classifier_rejects_quota_code_beneath_generic_server_error_type() {
        let payload = json!({"error":{"type":"server_error","code":"insufficient_quota","message":"Our servers are currently overloaded. Please try again later."}});
        assert!(!is_capacity_error_payload(
            &payload,
            Some(http::StatusCode::TOO_MANY_REQUESTS)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_to_responses_capacity_failure_reconnects_after_message_start() {
        let retry = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered anthropic\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[retry]))]);
        let initial = ok_chunks(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\"}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Our servers are currently overloaded\"}}\n\n",
        ]);
        let upstream =
            create_resilient_anthropic_upstream_sse_stream(initial, Some(reconnector), true, None);
        let converted =
            super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic(
                upstream,
            );
        let out = collect(converted).await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("recovered anthropic"));
        assert!(!out.contains("overloaded_error"));
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_to_responses_transport_drop_retries_after_reconnect_failure() {
        let retry = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered after reconnect failure\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let (reconnector, calls) = scripted_reconnector(vec![
            Ok(streamed_response(&[retry])),
            Err(ProxyError::ForwardFailed("first reconnect failed".into())),
        ]);
        let reconnector = reconnector.with_max_retries(2);
        let initial = chunks_then_error(&[
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\"}}\n\n",
        ]);
        let upstream =
            create_resilient_anthropic_upstream_sse_stream(initial, Some(reconnector), true, None);
        let converted =
            super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic(
                upstream,
            );
        let out = collect(converted).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("recovered after reconnect failure"));
        assert!(
            !out.contains("stream_error"),
            "unexpected terminal error: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_json_replay_preserves_terminal_evidence_after_keepalive() {
        use super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic;

        for (body, expected_code, expected_retryable) in [
            (
                r#"{"type":"error","error":{"code":"response_pending","retryable":false}}"#,
                "response_pending",
                json!(false),
            ),
            (
                r#"{"type":"error","error":{"code":"turn_cancelled","retryable":true}}"#,
                "cancelled",
                json!(false),
            ),
            (
                r#"{"type":"message","content":[]}"#,
                "response_pending",
                json!(false),
            ),
            (
                r#"{"type":"error","error":{"code":"overloaded_error"},"content":[{"type":"text","text":"fixture output"}]}"#,
                "response_pending",
                json!(false),
            ),
            (
                r#"{"type":"error","error":{"type":"api_error","code":"server_error","message":"redacted upstream failure"}}"#,
                "server_error",
                Value::Null,
            ),
        ] {
            // The scheduled transport replay emits a heartbeat before its
            // response arrives, permanently selecting SSE in the converter.
            // Split the replay JSON and add an SSE-looking blank line to make
            // sure it cannot vanish and become a synthetic stream truncation.
            let replay = streamed_response(&[&body[..1], &body[1..], "\n\n"]);
            let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
            let upstream = create_resilient_anthropic_upstream_sse_stream(
                chunks_then_error(&[]),
                Some(reconnector),
                true,
                None,
            );
            let output = collect(create_responses_sse_stream_from_anthropic(upstream)).await;
            assert!(output.starts_with(": ping\n\n"), "{output}");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{output}");
            assert!(!output.contains("event: response.completed"), "{output}");
            assert!(!output.contains("stream_truncated"), "{output}");
            let failure = output
                .split("\n\n")
                .find(|block| block.starts_with("event: response.failed"))
                .and_then(|block| raw_responses_sse_payload(block.as_bytes()))
                .expect("expected a translated replay error");
            assert_eq!(failure["response"]["error"]["code"], expected_code);
            assert_eq!(
                failure["response"]["error"]["retryable"],
                expected_retryable
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_json_capacity_replay_uses_the_existing_retry_budget() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"redacted capacity error"}}"#;
        let replay = streamed_response(&[&body[..1], &body[1..], "\n\n"]);
        let (reconnector, calls) = scripted_reconnector(vec![Ok(replay)]);
        let upstream = create_resilient_anthropic_upstream_sse_stream(
            chunks_then_error(&[]),
            Some(reconnector.with_max_retries(1)),
            true,
            None,
        );
        let output = collect(
            super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic(
                upstream,
            ),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{output}");
        assert!(output.contains("event: response.failed"), "{output}");
        assert!(output.contains("overloaded_error"), "{output}");
        assert!(!output.contains("stream_truncated"), "{output}");
    }

    #[tokio::test(start_paused = true)]
    async fn chat_capacity_failure_after_text_is_not_replayed() {
        let input = concat!(
            "data: {\"id\":\"chat_1\",\"choices\":[{\"delta\":{\"content\":\"visible\"}}]}\n\n",
            "event: error\ndata: {\"error\":{\"type\":\"model_at_capacity\",\"message\":\"Model is at capacity\"}}\n\n"
        );
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let upstream = create_resilient_chat_sse_stream_with_context(
            ok_chunks(&[input]),
            Some(reconnector.with_capacity_retry(true)),
            None,
        );
        let converted =
            super::super::streaming_codex_chat::create_responses_sse_stream_from_chat(upstream);
        let out = collect(converted).await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("visible"));
        assert!(out.contains("model_at_capacity"));
        assert!(out.contains("event: response.failed"));
        assert!(!out.contains("event: response.completed"));
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_capacity_failure_after_text_is_not_replayed() {
        let input = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"visible\"}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}\n\n"
        );
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let upstream = create_resilient_anthropic_upstream_sse_stream(
            ok_chunks(&[input]),
            Some(reconnector),
            true,
            None,
        );
        let converted =
            super::super::streaming_codex_anthropic::create_responses_sse_stream_from_anthropic(
                upstream,
            );
        let out = collect(converted).await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("visible"));
        assert!(out.contains("overloaded_error"));
        assert!(out.contains("event: response.failed"));
        assert!(!out.contains("event: response.completed"));
    }

    #[test]
    fn capacity_classifier_rejects_quota_auth_and_bare_retry_later() {
        for payload in [
            json!({"error":{"type":"insufficient_quota","message":"quota exhausted"}}),
            json!({"error":{"type":"authentication_error","message":"invalid token"}}),
            json!({"error":{"type":"invalid_request_error","message":"Please try again later"}}),
        ] {
            assert!(!is_capacity_error_payload(&payload, None), "{payload}");
        }
        for status in [
            http::StatusCode::BAD_GATEWAY,
            http::StatusCode::SERVICE_UNAVAILABLE,
            http::StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(!is_capacity_error_payload(
                &json!({"error":{"type":"server_error","message":"Please try again later"}}),
                Some(status),
            ));
        }
    }

    #[test]
    fn capacity_plan_honors_the_configured_wait_cap() {
        let wait = ReconnectWaitState::default();
        assert_eq!(
            wait.plan_delay(3, true, false, None, Some(Duration::ZERO)),
            Some(Duration::from_secs(20 * 60))
        );
        assert_eq!(
            wait.plan_delay(3, true, false, None, Some(Duration::from_secs(60))),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn transport_retry_after_capacity_wait_uses_short_transport_tier() {
        let wait = ReconnectWaitState {
            long_wait_capacity: true,
            total_delay: Duration::from_secs(239),
            ..Default::default()
        };
        assert_eq!(
            wait.plan_delay(2, false, false, None, None),
            Some(backoff_delay(2))
        );
    }

    #[test]
    fn capacity_classifier_accepts_explicit_concurrency_pressure_and_marks_long_wait() {
        for message in [
            "concurrent limit reached",
            "Concurrency limit reached for this model",
            "Too many concurrent requests",
            "Maximum number of concurrent requests reached",
            "We're currently experiencing high demand",
        ] {
            let payload = json!({"error":{"type":"server_error","message":message}});
            assert!(is_capacity_error_payload(&payload, None), "{message}");
            assert!(
                capacity_error_requires_long_wait(&payload),
                "expected long-wait marker for {message}"
            );
        }

        let ordinary =
            json!({"error":{"type":"server_is_overloaded","message":"Please try again later"}});
        assert!(is_capacity_error_payload(&ordinary, None));
        assert!(!capacity_error_requires_long_wait(&ordinary));
        let overloaded = json!({"error":{"type":"server_error","message":"Our servers are currently overloaded. Please try again later."}});
        assert!(is_capacity_error_payload(&overloaded, None));
        assert!(capacity_error_requires_long_wait(&overloaded));
        assert_eq!(capacity_retry_delay(1), Duration::from_secs(5 * 60));
        assert_eq!(capacity_retry_delay(2), Duration::from_secs(10 * 60));
        assert_eq!(capacity_retry_delay(3), Duration::from_secs(20 * 60));
        assert_eq!(capacity_retry_delay(5), Duration::from_secs(80 * 60));
        let cap = Duration::from_secs(60);
        assert_eq!(capacity_retry_delay_with_cap(1, cap), cap);
        assert_eq!(capacity_retry_delay_with_cap(3, cap), cap);
        assert_eq!(
            capacity_retry_delay_with_cap(1, Duration::ZERO),
            Duration::from_secs(5 * 60)
        );
        assert!(!capacity_error_requires_long_wait(&json!({
            "error": {"type": "insufficient_quota", "message": "quota exhausted"}
        })));
    }

    #[test]
    fn capacity_classifier_accepts_explicit_gateway_capacity_codes_without_message_markers() {
        for payload in [
            json!({"error":{"code":"gateway_concurrency_limit","message":"Gateway is busy"}}),
            json!({"response":{"error":{"code":"gateway_concurrency_limit","message":"Gateway is busy"}}}),
            json!({"code":" GATEWAY_CONCURRENCY_LIMIT ","message":"Gateway is busy"}),
            json!({"error":{"code":"gateway_queue_full","message":"Gateway is busy"}}),
            json!({"response":{"error":{"code":"gateway_queue_full","message":"Gateway is busy"}}}),
            json!({"code":" GATEWAY_QUEUE_FULL ","message":"Gateway is busy"}),
        ] {
            assert!(is_capacity_error_payload(&payload, None));
            assert!(capacity_error_requires_long_wait(&payload));
            assert!(is_gateway_capacity_pressure_payload(&payload));
            assert!(is_capacity_error_response(
                http::StatusCode::OK,
                Some(&payload.to_string())
            ));
        }
        for code in [
            "unknown_limit",
            "not_gateway_concurrency_limit",
            "gateway_concurrency_limit_unknown",
            "gateway_queue_full_unknown",
        ] {
            let payload = json!({"error":{"code":code,"message":"Gateway is busy"}});
            assert!(!is_capacity_error_payload(&payload, None));
            assert!(!capacity_error_requires_long_wait(&payload));
            assert!(!is_gateway_capacity_pressure_payload(&payload));
        }
    }

    #[test]
    fn capacity_classifier_gateway_capacity_codes_keep_permanent_guards() {
        for code in ["gateway_concurrency_limit", "gateway_queue_full"] {
            for payload in [
                json!({"error":{"code":code,"type":"authentication_error","message":"Authentication rejected"}}),
                json!({"error":{"code":code,"type":"permission_denied","message":"Permission denied"}}),
                json!({"response":{"error":{"code":code,"message":"Daily quota exhausted"}}}),
                json!({"error":{"code":code,"retryable":false,"message":"Gateway is busy"}}),
                json!({"error":{"code":code,"message":"Do not retry this request"}}),
            ] {
                assert!(permanent_reconnect_payload(&payload).is_some(), "{payload}");
                assert!(!is_capacity_error_payload(&payload, None));
                assert!(!capacity_error_requires_long_wait(&payload));
                assert!(!is_gateway_capacity_pressure_payload(&payload));
            }
        }
    }

    #[test]
    fn capacity_classifier_preserves_terminal_categories_with_concurrency_wording() {
        for error_type in [
            "authentication_error",
            "permission_denied",
            "invalid_request_error",
        ] {
            let payload = json!({"error": {
                "type": error_type,
                "message": "Concurrent usage limit reached"
            }});
            assert!(!is_capacity_error_payload(&payload, None), "{error_type}");
            assert!(!capacity_error_requires_long_wait(&payload), "{error_type}");

            // A positive retry-window phrase must not turn the narrow usage
            // exception into permission to bypass another terminal category.
            let with_retry_window = json!({"error": {
                "type": error_type,
                "message": "Concurrent usage limit reached. Please try again later"
            }});
            assert!(permanent_reconnect_payload(&with_retry_window).is_some());
            assert!(!is_retryable_usage_limit_payload(&with_retry_window));
            assert!(!is_capacity_error_payload(&with_retry_window, None));
            assert!(!capacity_error_requires_long_wait(&with_retry_window));
        }

        let payload = json!({"error": {
            "type": "server_error",
            "message": "Concurrent usage limit reached"
        }});
        assert!(!is_capacity_error_payload(&payload, None));
        assert!(!is_capacity_error_response(
            http::StatusCode::TOO_MANY_REQUESTS,
            Some(&payload.to_string())
        ));
    }

    #[test]
    fn capacity_classifier_rejects_normalized_daily_usage_limit_code() {
        let payload = json!({"response": {"error": {
            "type": "daily_usage_limit",
            "message": "Please try again later"
        }}});
        assert!(!is_retryable_usage_limit_payload(&payload));
        assert!(!is_capacity_error_payload(&payload, None));
        assert!(!is_capacity_error_response(
            http::StatusCode::TOO_MANY_REQUESTS,
            Some(&payload.to_string())
        ));
    }

    #[test]
    fn capacity_classifier_accepts_temporary_usage_limit_but_keeps_hard_limits_terminal() {
        let temporary = json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "You've hit your usage limit. Please try again later."
            }
        });
        assert!(is_retryable_usage_limit_payload(&temporary));
        assert!(is_capacity_error_payload(
            &temporary,
            Some(http::StatusCode::TOO_MANY_REQUESTS)
        ));
        assert!(capacity_error_requires_long_wait(&temporary));

        for message in [
            "Daily usage limit reached; please try again later",
            "Quota exhausted; retry later",
            "Billing limit reached; retry later",
        ] {
            let payload = json!({
                "error": {"type": "usage_limit_reached", "message": message}
            });
            assert!(!is_retryable_usage_limit_payload(&payload), "{message}");
            assert!(!is_capacity_error_payload(&payload, None), "{message}");
        }
    }

    #[test]
    fn capacity_classifier_rejects_unclassified_server_load_statuses() {
        for status in [
            http::StatusCode::BAD_GATEWAY,
            http::StatusCode::SERVICE_UNAVAILABLE,
            http::StatusCode::GATEWAY_TIMEOUT,
        ] {
            for body in [None, Some(""), Some(" \n\t"), Some("{}"), Some("null")] {
                assert!(
                    !is_capacity_error_response(status, body),
                    "status={status}, body={body:?}"
                );
            }
        }
        assert!(!is_capacity_error_response(
            http::StatusCode::TOO_MANY_REQUESTS,
            None,
        ));
        for body in [
            r#"{"error":{"type":"insufficient_quota","message":"quota exhausted"}}"#,
            r#"{"error":{"type":"authentication_error","message":"invalid token"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"unsupported parameter"}}"#,
            r#"{"error":{"type":"policy_violation","message":"request blocked"}}"#,
        ] {
            assert!(!is_capacity_error_response(
                http::StatusCode::SERVICE_UNAVAILABLE,
                Some(body),
            ));
        }
        assert!(is_capacity_error_response(
            http::StatusCode::SERVICE_UNAVAILABLE,
            Some("Our servers are currently overloaded. Please try again later."),
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_clean_eof_before_content_recovers() {
        let retry_body = [created(), text_delta("recovered"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[&retry_body]))]);
        let out = collect(create_resilient_responses_sse_stream(
            ok_chunks(&[&created()]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(out.matches("event: response.created").count(), 1);
        assert!(out.contains("recovered"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_transport_retry_budget_is_bounded() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let out = collect(create_resilient_responses_sse_stream(
            chunks_then_error(&[&created()]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        assert!(out.contains("自动重连已耗尽"));
        assert!(!out.contains("event: response.completed"));
    }

    #[test]
    fn native_sse_type_projection_matches_value_validation() {
        let excessive_depth = format!(
            "{{\"type\":\"error\",\"ignored\":{}0{}}}",
            "[".repeat(129),
            "]".repeat(129)
        );
        for data in [
            r#"{"type":"error","ignored":1e400}"#,
            r#"{"type":"error","ignored":{"number":-1e400}}"#,
            r#"{"type":"error","ignored":"\ud800"}"#,
            r#"{"type":"error","ignored":1} trailing"#,
            r#"{"\u0074ype":"escaped","ignored":[true,null,{"number":1.25}]}"#,
            r#"{"type":"first","type":"last"}"#,
            r#"{"type":null,"type":"last"}"#,
            r#"{"type":"first","type":{"nested":"value"}}"#,
            excessive_depth.as_str(),
        ] {
            let expected = serde_json::from_str::<Value>(data)
                .ok()
                .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned));
            assert_eq!(data_line_event_type(data), expected, "{data}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_ignored_invalid_data_keeps_named_scaffold_precedence() {
        let excessive_depth = format!(
            "{{\"type\":\"error\",\"ignored\":{}0{}}}",
            "[".repeat(129),
            "]".repeat(129)
        );
        for data in [
            r#"{"type":"error","ignored":1e400}"#,
            excessive_depth.as_str(),
        ] {
            let wire = format!(
                "data: {data}\nevent: message_start\ndata: \n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            );
            NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
            NATIVE_SSE_TYPE_PARSES.with(|count| count.set(0));
            let output = collect(create_resilient_anthropic_upstream_sse_stream(
                ok_chunks(&[&wire]),
                None,
                true,
                None,
            ))
            .await;
            assert_eq!(output, wire);
            NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 2));
            NATIVE_SSE_TYPE_PARSES.with(|count| assert_eq!(count.get(), 1));
        }
    }

    #[test]
    fn native_sse_payload_is_parsed_once_with_legacy_field_precedence() {
        for (block, expected_event, payload_present, full_parses, type_parses) in [
            (
                "data: {\"type\":\"delta\"}\nevent: named\n\n",
                Some("delta"),
                true,
                1,
                0,
            ),
            (
                "event: named\ndata: {\"type\":\"delta\"}\n\n",
                Some("named"),
                true,
                1,
                0,
            ),
            (
                "data: {\"type\":\"delta\",\nevent: named\ndata: \"text\":\"fixture\"}\n\n",
                Some("named"),
                true,
                1,
                1,
            ),
            (
                "data: {\"type\":\"delta\"}\ndata: \nevent: named\n\n",
                Some("delta"),
                true,
                1,
                1,
            ),
            (
                "data: {\"type\":\"delta\"}\ndata: {}\n\n",
                Some("delta"),
                false,
                1,
                1,
            ),
            (
                "data: malformed\nevent: named\n\n",
                Some("named"),
                false,
                1,
                0,
            ),
            ("data: [DONE]\n\n", None, false, 0, 0),
            (
                "data: {\"type\":null,\"type\":\"last\"}\ndata: \n\n",
                Some("last"),
                true,
                1,
                1,
            ),
        ] {
            NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
            NATIVE_SSE_TYPE_PARSES.with(|count| count.set(0));
            let (event, payload) = raw_responses_sse_event_and_payload(block.as_bytes());
            assert_eq!(event.as_deref(), expected_event, "{block}");
            assert_eq!(payload.is_some(), payload_present, "{block}");
            NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), full_parses, "{block}"));
            NATIVE_SSE_TYPE_PARSES.with(|count| assert_eq!(count.get(), type_parses, "{block}"));
        }
        assert_eq!(
            raw_responses_sse_event_and_payload(b"data: \xff\n\n"),
            (None, None)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_fragmented_frames_share_one_payload_parse() {
        for size in [16, 64 * 1024] {
            let wire = format!(
                ": heartbeat\r\n\r\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"fixture\"}}}}\n\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\r\nevent: response.created\r\n\r\nevent: response.completed\r\ndata: {{\"type\":\"response.completed\",\r\ndata: \"response\":{{\"status\":\"completed\"}}}}\r\n\r\n",
                "x".repeat(size)
            );
            for chunk_size in [1, 97, 8192] {
                let chunks: Vec<Result<Bytes, std::io::Error>> = wire
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
                NATIVE_SSE_TYPE_PARSES.with(|count| count.set(0));
                let output = collect(create_resilient_responses_sse_stream(
                    Box::pin(stream::iter(chunks)),
                    None,
                ))
                .await;
                assert_eq!(output, wire);
                NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 3));
                NATIVE_SSE_TYPE_PARSES.with(|count| assert_eq!(count.get(), 0));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn anthropic_retry_frames_share_one_payload_parse() {
        for size in [16, 64 * 1024] {
            let wire = format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"fixture\"}}}}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"{}\"}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                "x".repeat(size)
            );
            for chunk_size in [1, 97] {
                let chunks: Vec<Result<Bytes, std::io::Error>> = wire
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
                let output = collect(create_resilient_anthropic_upstream_sse_stream(
                    Box::pin(stream::iter(chunks)),
                    None,
                    true,
                    None,
                ))
                .await;
                assert_eq!(output, wire);
                NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 3));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn chat_capacity_retry_reuses_error_payload_and_does_not_parse_done() {
        let retry = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let failure = sse(
            "error",
            json!({
                "error": {"type": "overloaded_error", "message": "Model is at capacity"},
                "ignored": "x".repeat(64 * 1024),
            }),
        );
        let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[retry]))]);
        NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
        let output = collect(create_resilient_chat_sse_stream_with_context(
            ok_chunks(&[&failure]),
            Some(reconnector.with_capacity_retry(true)),
            None,
        ))
        .await;
        // A scheduled retry emits its immediate heartbeat before the short
        // backoff. The ready scripted reconnect needs no later keepalive.
        assert_eq!(output, format!(": ping\n\n{retry}"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 2));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_error_normalization_reuses_the_parsed_payload() {
        let failure = sse(
            "response.error",
            json!({
                "type": "response.error",
                "error": {"code": "invalid_api_key", "message": "fixture rejection"},
                "ignored": "x".repeat(64 * 1024)
            }),
        );
        NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
        let output = collect(create_resilient_responses_sse_stream(
            ok_chunks(&[&failure]),
            None,
        ))
        .await;
        NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 1));
        assert!(output.contains("event: response.failed"));
        assert!(output.contains("invalid_api_key"));
    }

    #[tokio::test(start_paused = true)]
    async fn messages_stream_reuses_accepted_payloads_across_capacity_replay() {
        for size in [1, 32 * 1024] {
            let first_created = created();
            let first_failure = capacity_failed("model_at_capacity", "Model is at capacity");
            let delta = text_delta(&"x".repeat(size));
            let terminal = sse(
                "response.error",
                json!({
                    "type": "response.error",
                    "response": {"usage": {"input_tokens": 10}},
                    "error": {"code": "invalid_api_key", "message": "fixture rejection"}
                }),
            );
            let (reconnector, calls) = scripted_reconnector(vec![Ok(streamed_response(&[
                &first_created,
                &delta,
                &terminal,
            ]))]);
            let initial = format!("{first_created}{first_failure}");
            let chunks = initial
                .as_bytes()
                .chunks(1)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();
            NATIVE_SSE_JSON_PARSES.with(|count| count.set(0));
            let frames = create_resilient_responses_sse_frames(
                Box::pin(stream::iter(chunks)),
                Some(200),
                Some(reconnector.with_capacity_retry(true)),
                None,
                true,
                true,
            )
            .collect::<Vec<_>>()
            .await;
            NATIVE_SSE_JSON_PARSES.with(|count| assert_eq!(count.get(), 5));
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            let frames = frames.into_iter().map(Result::unwrap).collect::<Vec<_>>();
            let payloads = frames
                .iter()
                .filter_map(|frame| frame.payload.as_ref())
                .collect::<Vec<_>>();
            assert_eq!(payloads.len(), 3);
            assert_eq!(payloads[0]["type"], "response.created");
            assert_eq!(payloads[1]["delta"].as_str().unwrap().len(), size);
            assert_eq!(payloads[2]["type"], "response.failed");
            assert_eq!(payloads[2]["response"]["error"]["code"], "invalid_api_key");
            assert_eq!(payloads[2]["response"]["usage"]["input_tokens"], 10);
            let usage_frames = frames
                .iter()
                .filter(|frame| frame.collect_usage)
                .collect::<Vec<_>>();
            assert_eq!(usage_frames.len(), 1);
            assert_eq!(
                raw_responses_sse_payload(&usage_frames[0].bytes).as_ref(),
                Some(payloads[2])
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_preserves_field_order_and_multiline_completion() {
        let delta = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"fixture\"}\r\n",
            "event: response.created\r\n\r",
        );
        let completed = concat!(
            "\nevent: response.completed\r\n",
            "data: {\"type\":\"response.completed\",\r\n",
            "data: \"response\":{\"status\":\"completed\"}}\r\n\r\n",
        );
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let out = collect(create_resilient_responses_sse_stream(
            ok_chunks(&[delta, completed]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(out, [delta, completed].concat());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_failed_terminal_is_preserved_byte_for_byte() {
        let failure = sse(
            "response.failed",
            json!({"type":"response.failed","response":{"status":"failed","error":{"code":"rate_limit_exceeded","message":"try again later"}}}),
        );
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let out = collect(create_resilient_responses_sse_stream(
            ok_chunks(&[&failure]),
            Some(reconnector),
        ))
        .await;
        assert_eq!(out, failure);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_never_reconnects_after_output_item_done() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let item_done = sse(
            "response.output_item.done",
            json!({"type":"response.output_item.done","item":{"type":"function_call","name":"write_file"}}),
        );
        let first = ok_chunks(&[[created(), item_done].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "must not replay a completed item"
        );
        assert!(out.contains("response.output_item.done"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_surfaces_post_content_chunked_eof_as_protocol_error() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let first = chunks_then_named_error(
            &[[created(), text_delta("partial")].concat().as_str()],
            "error decoding response body: unexpected EOF during chunk size line",
        );

        let items: Vec<_> = create_resilient_responses_sse_frames(
            first,
            Some(200),
            Some(reconnector),
            None,
            true,
            true,
        )
        .collect()
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not replay output");
        assert!(
            items.iter().all(Result::is_ok),
            "the downstream HTTP body must close cleanly"
        );
        let diagnostics: Vec<_> = items
            .iter()
            .filter_map(|item| item.as_ref().ok()?.failure)
            .collect();
        assert_eq!(
            diagnostics,
            [FailureCause::new(
                FailureSource::Transport,
                "upstream_chunked_eof"
            )]
        );
        let out = items.into_iter().map(|item| item.unwrap().bytes).fold(
            String::new(),
            |mut output, bytes| {
                output.push_str(&String::from_utf8_lossy(&bytes));
                output
            },
        );
        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("上游响应流连接提前关闭"), "got: {out}");
        assert!(out.contains("HTTP 分块响应未完整结束"), "got: {out}");
        assert!(!out.contains("error decoding response body"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_semantic_output_eof_is_error_without_retry() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let first = ok_chunks(&[[created(), text_delta("partial")].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not replay output");
        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("terminal event"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_without_reconnector_still_rejects_missing_terminal() {
        let first = ok_chunks(&[[created(), text_delta("partial")].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(first, None)).await;

        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("terminal event"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_completed_with_failed_status_is_error() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let invalid_terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "failed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "not complete"}]
                    }]
                }
            }),
        );
        let first = ok_chunks(&[[created(), invalid_terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("status=failed"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_completed_with_incomplete_status_is_error() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let invalid_terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "incomplete",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "cut off"}]
                    }]
                }
            }),
        );
        let first = ok_chunks(&[[created(), invalid_terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("status=incomplete"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_reasoning_only_completed_is_error() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let reasoning = sse(
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "reasoning",
                    "content": [{"type": "reasoning_text", "text": "Need another tool."}]
                }
            }),
        );
        let invalid_terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{
                        "type": "reasoning",
                        "content": [{"type": "reasoning_text", "text": "Need another tool."}]
                    }]
                }
            }),
        );
        let first = ok_chunks(&[[created(), reasoning, invalid_terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("final output"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_completed_with_valid_tool_call_is_forwarded() {
        let tool = json!({
            "type": "function_call",
            "status": "completed",
            "call_id": "call_1",
            "name": "read_file",
            "arguments": "{\"path\":\"README.md\"}"
        });
        let item_done = sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "item": tool.clone()}),
        );
        let terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [tool]}
            }),
        );
        let first = ok_chunks(&[[created(), item_done, terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(first, None)).await;

        assert!(out.contains("event: response.completed"), "got: {out}");
        assert!(!out.contains("event: error"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_completed_with_compaction_output_is_forwarded() {
        let compaction = json!({
            "type": "compaction",
            "encrypted_content": "ocx1:YWJj"
        });
        let item_done = sse(
            "response.output_item.done",
            json!({"type": "response.output_item.done", "item": compaction.clone()}),
        );
        let terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": [compaction]}
            }),
        );
        let first = ok_chunks(&[[created(), item_done, terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(first, None)).await;

        assert!(out.contains("event: response.completed"), "got: {out}");
        assert!(!out.contains("event: error"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_completed_with_incomplete_tool_call_is_error() {
        let terminal = sse(
            "response.completed",
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{
                        "type": "function_call",
                        "status": "completed",
                        "call_id": "call_1",
                        "name": "",
                        "arguments": "{}"
                    }]
                }
            }),
        );
        let first = ok_chunks(&[[created(), terminal].concat().as_str()]);

        let out = collect(create_resilient_responses_sse_stream(first, None)).await;

        assert!(out.contains("event: response.failed"), "got: {out}");
        assert!(out.contains("structurally incomplete"), "got: {out}");
        assert!(!out.contains("event: response.completed"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_terminal_incomplete_stops_following_events() {
        let named_only = json!({
            "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"}
            }
        });
        let mut typed = named_only.clone();
        typed["type"] = json!("response.incomplete");
        for payload in [named_only, typed] {
            let (reconnector, calls) = scripted_reconnector(vec![]);
            let incomplete = sse("response.incomplete", payload);
            let input = [created(), incomplete.clone(), text_delta("must-not-leak")].concat();

            let out = collect(create_resilient_responses_sse_stream(
                ok_chunks(&[&input]),
                Some(reconnector),
            ))
            .await;

            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(out, [created(), incomplete].concat());
        }
    }

    #[test]
    fn native_responses_transport_error_message_distinguishes_true_timeout() {
        let timeout = std::io::Error::new(std::io::ErrorKind::TimedOut, "operation timed out");

        assert_eq!(
            native_responses_transport_error_message(&timeout),
            "上游响应流读取超时，请检查网络或代理后重试"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_reconnects_after_comment_keepalive() {
        let retry_body = [created(), text_delta("recovered"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let first = chunks_then_error(&[created().as_str(), ": upstream-ping\n\n"]);

        let out = collect(create_resilient_responses_sse_stream(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("recovered"));
    }

    #[tokio::test(start_paused = true)]
    async fn premature_eof_without_terminal_event_retries() {
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let (reconnector, calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        // 干净 EOF：无传输错误，也没有任何终止事件（Codex CLI 同样视为可重试）。
        let first = ok_chunks(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn no_retry_after_content_reached_client() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let first = chunks_then_error(&[[created(), text_delta("partial")].concat().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(out.contains("partial"));
        assert!(out.contains("\"type\":\"stream_error\""));
    }

    #[tokio::test(start_paused = true)]
    async fn upstream_semantic_failure_is_not_retried() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let failed = sse(
            "response.failed",
            json!({"type":"response.failed","response":{"status":"failed","error":{"type":"server_error","message":"backend exploded"}}}),
        );
        let first = ok_chunks(&[[created(), failed].concat().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(out.contains("backend exploded"));
    }

    #[tokio::test(start_paused = true)]
    async fn spoofed_stream_error_type_from_upstream_is_not_retried() {
        let (reconnector, calls) = scripted_reconnector(vec![]);
        // 上游语义性 error 事件的 error.type 逐字透传；恰好叫 "stream_error"
        // 也不能触发重试——只有转换器附加了 marker 注释行的中断才可重试。
        let spoofed = sse(
            "error",
            json!({"type":"error","error":{"type":"stream_error","message":"upstream says no"}}),
        );
        let first = ok_chunks(&[[created(), spoofed].concat().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(out.contains("upstream says no"), "got: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn exhausts_bounded_retries_then_surfaces_error() {
        // 每次重连都成功建立、随即掐断：耗尽全部 5 次后必须把错误交给客户端。
        let script: Vec<Result<ProxyResponse, ProxyError>> = (0..5)
            .map(|_| {
                Ok(ProxyResponse::streamed(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    stream::iter(vec![
                        Ok(Bytes::from(created())),
                        Err(std::io::Error::other("connection reset")),
                    ]),
                ))
            })
            .collect();
        let (reconnector, calls) = scripted_reconnector(script);
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 5);
        assert!(out.contains("after 5 reconnect attempt(s)"), "got: {out}");
        assert_eq!(out.matches("event: message_start").count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_failure_counts_as_attempt() {
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        // 脚本按 pop() 逆序消费：两次失败后第三次成功。
        let (reconnector, calls) = scripted_reconnector(vec![
            Ok(streamed_response(&[retry_body.as_str()])),
            Err(ProxyError::ForwardFailed("connect refused".into())),
            Err(ProxyError::ForwardFailed("connect refused".into())),
        ]);
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn non_success_reconnect_status_counts_as_attempt() {
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let (reconnector, calls) = scripted_reconnector(vec![
            Ok(streamed_response(&[retry_body.as_str()])),
            Ok(ProxyResponse::buffered(
                http::StatusCode::BAD_GATEWAY,
                http::HeaderMap::new(),
                Bytes::new(),
            )),
        ]);
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(out.contains("event: message_stop"));
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_ping_emitted_during_retry_when_message_start_sent() {
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let (reconnector, _calls) =
            scripted_reconnector(vec![Ok(streamed_response(&[retry_body.as_str()]))]);
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert!(
            out.contains("event: ping"),
            "expected keepalive ping: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_pings_flow_during_slow_reconnect() {
        // connect 挂 25 秒才成功：期间必须周期性发 ping，否则下游 passthrough
        // 的 120s 空闲超时会在真实场景中掐掉这次合法的重试。
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let calls = Arc::new(AtomicU32::new(0));
        let calls_clone = calls.clone();
        let body = Arc::new(Mutex::new(Some(retry_body)));
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                let body = body.lock().unwrap().take().expect("single reconnect");
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(25)).await;
                    Ok(streamed_response(&[body.as_str()]))
                })
            }),
            Duration::ZERO,
        );
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("event: message_stop"));
        // 重连前 1 次 + 25 秒连接期间（10s/20s 处）至少 2 次。
        assert!(
            out.matches("event: ping").count() >= 3,
            "expected keepalive pings during slow reconnect: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_pings_flow_while_awaiting_first_reconnected_event() {
        // 重连秒回，但新流 30 秒后才产出首个事件；等待期间同样要发 ping。
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let delayed = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            stream::once(async move {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(Bytes::from(retry_body))
            }),
        );
        let (reconnector, calls) =
            scripted_reconnector_with_timeout(vec![Ok(delayed)], Duration::from_secs(60));
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(out.contains("event: message_stop"));
        assert!(
            out.matches("event: ping").count() >= 3,
            "expected keepalive pings while awaiting first event: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_silence_emits_keepalive_pings_without_retry() {
        // message_start 之后上游静默 60 秒（推理模型隐藏思考）：期间必须周期性
        // 发 ping 喂下游空闲计时器，且不得触发重连——静默不是中断。
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let tail = [text_delta("ok"), completed()].concat();
        let first = delayed_chunks(&created(), Duration::from_secs(60), &tail);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
        let pings = out.matches("event: ping").count();
        assert!(
            pings >= 4,
            "expected keepalive pings during thinking silence, got {pings}: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_silence_keepalive_stops_at_limit() {
        // 上游静默远超上限：心跳只覆盖前 300 秒，之后停发，
        // 把死流的裁决权交还给外层空闲超时。
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let tail = [text_delta("ok"), completed()].concat();
        let silence = UPSTREAM_SILENCE_KEEPALIVE_LIMIT + Duration::from_secs(100);
        let first = delayed_chunks(&created(), silence, &tail);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(out.contains("event: message_stop"));
        let pings = out.matches("event: ping").count();
        let cap =
            (UPSTREAM_SILENCE_KEEPALIVE_LIMIT.as_secs() / KEEPALIVE_INTERVAL.as_secs()) as usize;
        assert!(pings <= cap, "pings must stop at the limit, got {pings}");
        assert!(
            pings >= cap - 2,
            "expected pings up to the limit, got {pings} (cap {cap})"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_keepalive_before_message_start() {
        // message_start 之前（上游还没发 response.created）不发 ping：该阶段由
        // 首包超时语义治理，提前 ping 会向客户端伪造"响应已开始"。
        let (reconnector, calls) = scripted_reconnector(vec![]);
        let body = [created(), text_delta("ok"), completed()].concat();
        let first: ByteStream = Box::pin(stream::once(async move {
            tokio::time::sleep(Duration::from_secs(45)).await;
            Ok::<_, std::io::Error>(Bytes::from(body))
        }));
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 0, "must not reconnect");
        assert!(
            !out.contains("event: ping"),
            "no pings before message_start: {out}"
        );
        assert!(out.contains("event: message_stop"));
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_silence_pings_flow_without_reconnector() {
        // 心跳不依赖重连工厂：reconnector 为 None 的路径同样要保活思考期。
        let tail = [text_delta("ok"), completed()].concat();
        let first = delayed_chunks(&created(), Duration::from_secs(60), &tail);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first, None,
        ))
        .await;

        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
        let pings = out.matches("event: ping").count();
        assert!(
            pings >= 4,
            "expected keepalive pings during thinking silence, got {pings}: {out}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn silent_reconnected_stream_times_out_and_retries_again() {
        // 重连成功但新流静默挂起：首包超时后计入尝试次数并再次重连。
        let retry_body = [created(), text_delta("ok"), completed()].concat();
        let hanging = ProxyResponse::streamed(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            stream::pending::<Result<Bytes, std::io::Error>>(),
        );
        // pop() 逆序消费：先挂起流，再成功流。
        let (reconnector, calls) = scripted_reconnector_with_timeout(
            vec![Ok(streamed_response(&[retry_body.as_str()])), Ok(hanging)],
            Duration::from_secs(5),
        );
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first,
            Some(reconnector),
        ))
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(out.contains("event: message_stop"));
        assert!(!out.contains("event: error"), "unexpected error in: {out}");
    }

    #[tokio::test(start_paused = true)]
    async fn passthrough_without_reconnector_preserves_current_behavior() {
        let first = chunks_then_error(&[created().as_str()]);
        let out = collect(create_resilient_anthropic_sse_stream_from_responses(
            first, None,
        ))
        .await;

        assert!(out.contains("\"type\":\"stream_error\""));
    }
}
