//! 请求处理器
//!
//! 处理各种API端点的HTTP请求
//!
//! 重构后的结构：
//! - 通用逻辑提取到 `handler_context` 和 `response_processor` 模块
//! - 各 handler 只保留独特的业务逻辑
//! - Claude 的格式转换逻辑保留在此文件（用于 OpenRouter 旧接口回退）

#[cfg(test)]
use super::codex_turn_recovery::schedule_turn_recovery;
use super::{
    codex_subagent_reasoning::desktop_recovery_metadata,
    codex_turn_recovery::{
        apply_recovery_decision, begin_turn, final_http_recovery_decision,
        handle_recovery_forward_error, observe_final_turn_interruption,
        observe_responses_turn_json, observe_responses_turn_stream, parse_final_http_error_json,
        parsed_final_http_recovery_decision, provider_fingerprint, retire_uninspectable_response,
        track_turn, unparsed_final_http_recovery_decision, RecoveryDecision, TurnRecoveryContext,
        MAX_RECOVERY_BODY_BYTES,
    },
    content_encoding::{
        decompress_body_with_limit, get_content_encoding, is_supported_content_encoding,
        CodexInboundEncoding, MAX_REQUEST_BODY_BYTES,
    },
    error_mapper::{
        actionable_upstream_error_message, get_error_message, map_proxy_error_to_status,
        upstream_html_error_message,
    },
    external_openai_api::{
        self, ExternalOpenAiApiAuthError, ExternalOpenAiApiBackendType, ExternalOpenAiApiProfile,
    },
    forwarder::{
        terminal_outcome_forward_error, ActiveConnectionGuard, CodexRealtimeWebSocketStream,
    },
    handler_config::{
        CLAUDE_PARSER_CONFIG, CODEX_PARSER_CONFIG, GEMINI_PARSER_CONFIG, OPENAI_PARSER_CONFIG,
    },
    handler_context::{RequestContext, StreamingTimeoutConfig},
    hyper_client::{
        response_declares_event_stream, response_declares_json, response_has_identity_encoding,
        sniff_response_sse_prefix, ProxyResponse, MAX_RESPONSE_BODY_BYTES,
    },
    orchestration_runtime,
    providers::{
        codex_chat_common::extract_reasoning_field_text,
        codex_chat_history::{record_responses_sse_event, record_responses_sse_stream},
        codex_reasoning_mapping::{
            create_desktop_reasoning_mapping_stream, map_completed_response_for_desktop,
        },
        codex_terminal::{
            deferred_usage_limit_period, explicit_retry_decision, terminal_error_payload,
        },
        get_adapter, get_claude_api_format,
        hosted_tools::bridge::HOSTED_TOOL_LOOP_HEADER,
        openai_compat,
        streaming::create_anthropic_sse_stream,
        streaming_codex_anthropic::{
            create_responses_sse_stream_from_anthropic_with_context,
            responses_sse_events_from_anthropic_message,
        },
        streaming_codex_chat::{
            create_responses_sse_stream_from_chat_with_context_and_projection,
            HOSTED_TOOL_STREAM_RESPONSE_HEADER,
        },
        streaming_gemini::create_anthropic_sse_stream_from_gemini,
        streaming_retry::{
            create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context,
            create_resilient_anthropic_upstream_sse_stream,
            create_resilient_chat_sse_stream_with_context, create_resilient_responses_sse_frames,
            create_resilient_responses_sse_stream_with_context,
            observe_codex_responses_retry_events, ByteStream, NativeResponsesFrame,
            StreamLogContext, StreamReconnector,
        },
        transform, transform_codex_anthropic, transform_codex_chat,
        transform_codex_responses_namespace, transform_codex_responses_xai_sanitize,
        transform_gemini, transform_responses,
    },
    response_processor::{
        build_streaming_response, create_logged_passthrough_stream,
        create_logged_preparsed_sse_stream, create_transformed_usage_collector,
        create_usage_collector, handle_non_streaming_with_history, process_response,
        process_response_with_stream_hint, read_decoded_body,
        strip_entity_headers_for_rebuilt_body, strip_hop_by_hop_response_headers,
        usage_logging_enabled, SseUsageCollector,
    },
    server::ProxyState,
    sse::{strip_sse_field, SseBlocks, SsePrefixMatch, SSE_FIELD_PREFIXES},
    types::*,
    usage::parser::TokenUsage,
    ProxyError,
};
use crate::app_config::AppType;
use crate::database::PRICING_SOURCE_REQUEST;
use crate::orchestration::{ModelApp, Route, PROFILE_PREFIX, ROLE_PREFIX};
use crate::protocol_compatibility::{
    capture_chat_json_shape, capture_chat_sse_stream,
    runtime_observer::observe_and_expire_protocol_profile, ProtocolCompatibilityRecord,
};
use crate::proxy::json_canonical::short_sha256_hex;
use axum::{
    extract::{
        ws::{Message as WsClientMessage, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::IntoResponse,
    Json,
};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde_json::{json, Value};

const FORCE_EXTERNAL_OPENAI_API_HEADER: &str = "x-cc-switch-external-openai-api";

async fn collect_request_body_with_limit(
    body: axum::body::Body,
    limit: usize,
) -> Result<Bytes, ProxyError> {
    Limited::new(body, limit)
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .map_err(|error| {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                ProxyError::InvalidRequest(format!(
                    "Request body exceeds size limit of {limit} bytes"
                ))
            } else {
                ProxyError::Internal(format!("Failed to read request body: {error}"))
            }
        })
}

async fn collect_request_body(body: axum::body::Body) -> Result<Bytes, ProxyError> {
    collect_request_body_with_limit(body, MAX_REQUEST_BODY_BYTES).await
}

// ============================================================================
// 健康检查和状态查询（简单端点）
// ============================================================================

/// 健康检查
pub async fn health_check() -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "status": "healthy",
            "timestamp": chrono::Utc::now().to_rfc3339(),
        })),
    )
}

/// 获取服务状态
pub async fn get_status(State(state): State<ProxyState>) -> Result<Json<ProxyStatus>, ProxyError> {
    let status = state.status.read().await.clone();
    Ok(Json(status))
}

/// 处理未显式注册的本地代理路径。
///
/// `/v1/*` 属于 OpenAI-compatible endpoint 面：已注册的 `/responses`、
/// `/chat/completions` 和 `/images/generations` 仍走专用 handler；其余未知路径
/// 进入 raw passthrough，保持原始 body/path/query 不变，避免每新增一个 OpenAI
/// endpoint 都要单独补 Axum 路由。非 `/v1/*` 路径继续返回结构化 404。
pub async fn handle_unregistered_proxy_endpoint(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let method = request.method().as_str().to_string();
    let endpoint = request
        .uri()
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str())
        .unwrap_or_else(|| request.uri().path())
        .to_string();
    let path = request.uri().path();
    let openai_compatible = looks_like_unregistered_openai_compatible_endpoint(path);

    if openai_compatible {
        log::info!("[proxy] raw_passthrough_endpoint: method={method} endpoint={endpoint}");
        super::codex_router_log::append_event(
            "raw_passthrough_endpoint",
            &[
                ("method", method.clone()),
                ("endpoint", endpoint.clone()),
                ("forwarded", "true".to_string()),
            ],
        );
        return handle_raw_openai_passthrough(State(state), request).await;
    }

    log::warn!("[proxy] ccswitch_route_not_found: method={method} endpoint={endpoint}");
    Ok((
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "message": format!("CCSwitchMulti local proxy has no route for {method} {endpoint}."),
                "type": "invalid_request_error",
                "code": "ccswitch_route_not_found",
                "param": "endpoint"
            }
        })),
    )
        .into_response())
}

/// 判断未知路径是否属于需要重点诊断的 OpenAI-compatible `/v1/...` 族。
fn looks_like_unregistered_openai_compatible_endpoint(path: &str) -> bool {
    path == "/v1"
        || path.starts_with("/v1/")
        || path == "/v1/v1"
        || path.starts_with("/v1/v1/")
        || path == "/codex/v1"
        || path.starts_with("/codex/v1/")
}

/// 透明转发未显式实现的 OpenAI-compatible `/v1/*` endpoint。
///
/// 该 handler 只把请求体解析副本用于 MultiRouter 选路；上游请求仍使用原始 bytes、
/// 原始 path/query 和原始内容类型。这样 multipart、音频、文件上传以及未来 OpenAI
/// endpoint 不会被 CCSwitchMulti 的 JSON handler 破坏。
pub async fn handle_raw_openai_passthrough(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    let endpoint = raw_openai_passthrough_endpoint_with_query(&uri);
    let is_image_request =
        method == axum::http::Method::POST && codex_image_edit_endpoint(&endpoint);
    let is_external_openai_client = !should_handle_as_codex_client(&headers);
    let route_body = if is_image_request && !is_external_openai_client {
        parse_image_passthrough_route_body(&headers, body_bytes.clone()).await?
    } else {
        parse_raw_openai_passthrough_route_body(&headers, body_bytes.clone())
    };
    let mut ctx = if is_external_openai_client {
        let external_api_profile = match external_openai_api::validate_request(&state.db, &headers)
        {
            Ok(profile) => profile,
            Err(err) => return Ok(external_openai_api_auth_error_response(err)),
        };
        let provider = match resolve_external_openai_compatible_provider_for_raw(
            &state,
            &route_body,
            &external_api_profile,
        )? {
            Some(provider) => provider,
            None => {
                return Ok(external_openai_api_route_error_response(
                    &request_model_from_body(&route_body),
                ))
            }
        };
        RequestContext::new_with_provider(
            &state,
            &route_body,
            &headers,
            AppType::Codex,
            "Codex",
            "codex",
            provider,
        )
        .await?
    } else {
        RequestContext::new(
            &state,
            &route_body,
            &headers,
            AppType::Codex,
            "Codex",
            "codex",
        )
        .await?
    };

    let is_stream = raw_openai_passthrough_request_is_streaming(&route_body, &headers);
    // Image edits use raw forwarding to preserve JSON/multipart uploads, but need the
    // same endpoint-specific official fallback as image generations. Do not relax
    // schema-v2 fail-closed routing for unrelated raw endpoints or external clients.
    let providers = if is_image_request && !is_external_openai_client {
        resolve_codex_image_generation_provider(&state, &ctx.provider, &route_body)?
            .map(|provider| vec![provider])
            .unwrap_or_else(|| ctx.get_providers())
    } else {
        ctx.get_providers()
    };
    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            method,
            &endpoint,
            route_body,
            body_bytes,
            headers,
            extensions,
            providers,
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    process_response_with_stream_hint(
        result.response,
        &ctx,
        &state,
        &OPENAI_PARSER_CONFIG,
        connection_guard,
        is_stream,
    )
    .await
}

/// Codex GPT-Live 的 HTTP call-create 仍走 raw passthrough，但 `forward_raw` 已
/// 对 `/v1/live` 做官方 backend 形态转换。
pub async fn handle_codex_realtime_http(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_raw_openai_passthrough(State(state), request).await
}

/// 处理 Codex GPT-Live WebSocket Upgrade。
///
/// 先完成上游握手，再向 Codex 返回 101；这样 `/v1/live` 不会像普通 raw HTTP
/// passthrough 一样把 Upgrade 请求当作无 body 的 GET 转发。
pub async fn handle_codex_realtime_websocket(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let route_body = json!({});
    let endpoint = raw_openai_passthrough_endpoint_with_query(&uri);
    let ctx = match RequestContext::new(
        &state,
        &route_body,
        &headers,
        AppType::Codex,
        "Codex",
        "codex",
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let forwarder = ctx.create_forwarder(&state);
    let upstream = match forwarder
        .open_codex_realtime_websocket(&AppType::Codex, &endpoint, &route_body, &headers)
        .await
    {
        Ok(upstream) => upstream,
        Err(err) => {
            log_forward_error(&state, &ctx, false, &err);
            return build_codex_proxy_error_response(&ctx, &endpoint, &err)
                .unwrap_or_else(|err| err.into_response());
        }
    };
    let session_id = ctx.session_id.clone();
    ws.on_upgrade(move |socket| async move {
        relay_codex_realtime_websocket(socket, upstream, session_id).await
    })
}

/// 双向透传 Codex GPT-Live WebSocket 消息。
async fn relay_codex_realtime_websocket(
    client: WebSocket,
    upstream_stream: CodexRealtimeWebSocketStream,
    _session_id: String,
) {
    let CodexRealtimeWebSocketStream(upstream) = upstream_stream;
    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();
    let client_to_upstream = async move {
        while let Some(Ok(message)) = client_rx.next().await {
            let is_close = matches!(message, WsClientMessage::Close(_));
            let Some(message) = ws_client_message_to_upstream(message) else {
                continue;
            };
            if upstream_tx.send(message).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
        let _ = upstream_tx.close().await;
    };
    let upstream_to_client = async move {
        while let Some(Ok(message)) = upstream_rx.next().await {
            let is_close = matches!(message, tokio_tungstenite::tungstenite::Message::Close(_));
            let Some(message) = ws_upstream_message_to_client(message) else {
                continue;
            };
            if client_tx.send(message).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
        let _ = client_tx.close().await;
    };
    tokio::join!(client_to_upstream, upstream_to_client);
}

fn ws_client_message_to_upstream(
    message: WsClientMessage,
) -> Option<tokio_tungstenite::tungstenite::Message> {
    use tokio_tungstenite::tungstenite::Message as UpstreamMessage;
    match message {
        WsClientMessage::Text(text) => Some(UpstreamMessage::Text(text.as_str().into())),
        WsClientMessage::Binary(binary) => Some(UpstreamMessage::Binary(binary)),
        WsClientMessage::Ping(ping) => Some(UpstreamMessage::Ping(ping)),
        WsClientMessage::Pong(pong) => Some(UpstreamMessage::Pong(pong)),
        WsClientMessage::Close(Some(frame)) => Some(UpstreamMessage::Close(Some(
            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::from(
                    frame.code,
                ),
                reason: frame.reason.as_str().into(),
            },
        ))),
        WsClientMessage::Close(None) => Some(UpstreamMessage::Close(None)),
    }
}

fn ws_upstream_message_to_client(
    message: tokio_tungstenite::tungstenite::Message,
) -> Option<WsClientMessage> {
    use axum::extract::ws::CloseFrame;
    use tokio_tungstenite::tungstenite::Message as UpstreamMessage;
    match message {
        UpstreamMessage::Text(text) => Some(WsClientMessage::Text(text.as_str().into())),
        UpstreamMessage::Binary(binary) => Some(WsClientMessage::Binary(binary)),
        UpstreamMessage::Ping(ping) => Some(WsClientMessage::Ping(ping)),
        UpstreamMessage::Pong(pong) => Some(WsClientMessage::Pong(pong)),
        UpstreamMessage::Close(Some(frame)) => Some(WsClientMessage::Close(Some(CloseFrame {
            code: frame.code.into(),
            reason: frame.reason.as_str().into(),
        }))),
        UpstreamMessage::Close(None) => Some(WsClientMessage::Close(None)),
        UpstreamMessage::Frame(_) => None,
    }
}

/// 从 raw passthrough 请求体中尽力解析 JSON 选路副本。
///
/// 解析失败不会阻断转发：multipart、音频或二进制 endpoint 本来就没有 JSON route body，
/// 此时返回空对象，让 MultiRouter 使用 official/default route 兜底。
fn parse_raw_openai_passthrough_route_body(headers: &HeaderMap, body_bytes: Bytes) -> Value {
    if body_bytes.is_empty() {
        return json!({});
    }

    let mut route_headers = headers.clone();
    match decode_codex_request_body(&mut route_headers, body_bytes) {
        Ok(decoded) => serde_json::from_slice::<Value>(&decoded).unwrap_or_else(|err| {
            log::debug!("[Codex] raw passthrough route body is not JSON: {err}");
            json!({})
        }),
        Err(err) => {
            log::debug!("[Codex] raw passthrough route body decode skipped: {err}");
            json!({})
        }
    }
}

/// Read only the multipart routing fields; never rebuild the uploaded image or mask.
/// Reject ambiguous model fields instead of sending an explicitly routed image to
/// the official fallback because its multipart model was invisible to JSON parsing.
async fn parse_image_passthrough_route_body(
    headers: &HeaderMap,
    body_bytes: Bytes,
) -> Result<Value, ProxyError> {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return Ok(parse_raw_openai_passthrough_route_body(headers, body_bytes));
    }
    let invalid =
        || ProxyError::InvalidRequest("Invalid image multipart routing fields".to_string());
    let boundary = multer::parse_boundary(content_type).map_err(|_| invalid())?;
    let mut route_headers = headers.clone();
    let decoded = decode_codex_request_body(&mut route_headers, body_bytes)?;
    let stream = futures::stream::once(async move { Ok::<_, std::convert::Infallible>(decoded) });
    let constraints = multer::Constraints::new().size_limit(
        multer::SizeLimit::new()
            .for_field("model", 1024)
            .for_field("stream", 16),
    );
    let mut multipart = multer::Multipart::with_constraints(stream, boundary, constraints);
    let mut route_body = json!({});
    while let Some(field) = multipart.next_field().await.map_err(|_| invalid())? {
        let name = match field.name() {
            Some("model") => "model",
            Some("stream") => "stream",
            _ => continue,
        };
        if field.file_name().is_some() || route_body.get(name).is_some() {
            return Err(invalid());
        }
        let value = field.bytes().await.map_err(|_| invalid())?;
        let value = std::str::from_utf8(&value).map_err(|_| invalid())?.trim();
        if name == "model" {
            if value.is_empty() {
                return Err(invalid());
            }
            route_body[name] = json!(value);
        } else {
            route_body[name] = json!(value.parse::<bool>().map_err(|_| invalid())?);
        }
    }
    Ok(route_body)
}

/// 判断 raw passthrough 是否请求 SSE 流式响应。
fn raw_openai_passthrough_request_is_streaming(route_body: &Value, headers: &HeaderMap) -> bool {
    route_body
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || headers
            .get(axum::http::header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .map(|accept| accept.to_ascii_lowercase().contains("text/event-stream"))
            .unwrap_or(false)
}

/// 将本地兼容别名还原为标准 OpenAI `/v1/*` endpoint。
///
/// `/codex/v1/*` 是 CCSwitchMulti 为 Codex 接管保留的入口别名，上游 OpenAI-compatible
/// provider 并不认识 `/codex` 前缀；raw passthrough 必须在发送前去掉该本地前缀。
fn raw_openai_passthrough_endpoint_with_query(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let normalized_path = path
        .strip_prefix("/codex/v1/")
        .map(|suffix| format!("/v1/{suffix}"))
        .or_else(|| (path == "/codex/v1").then(|| "/v1".to_string()))
        .unwrap_or_else(|| match path {
            "/v1/v1/images/edits" => "/v1/images/edits".to_string(),
            _ => path.to_string(),
        });
    match uri.query() {
        Some(query) => format!("{normalized_path}?{query}"),
        None => normalized_path,
    }
}

/// GET /v1/models — Codex model list (reachability check)
///
/// Codex CLI probes this endpoint at startup and deserializes the response as a
/// catalog with a top-level `models` field.  Return the cc-switch–managed model
/// catalog file directly so the format always matches what the current version
/// of Codex expects.
///
/// Only serves the catalog when the live config.toml still references the
/// cc-switch–owned `model_catalog_json`, using the same path ownership rules as
/// Codex live-setting import.
pub async fn handle_models(
    State(state): State<ProxyState>,
    headers: HeaderMap,
) -> Result<axum::response::Response, ProxyError> {
    let config_dir = crate::codex_config::get_codex_config_dir();
    let active_catalog_path = match crate::codex_config::read_codex_config_text() {
        Ok(config_text) => {
            crate::codex_config::resolve_cc_switch_catalog_path(&config_text, &config_dir)
        }
        Err(_) => None,
    };

    if should_handle_as_codex_client(&headers) {
        let catalog = if let Some(catalog_path) =
            active_catalog_path.as_ref().filter(|path| path.exists())
        {
            let text = crate::codex_config::read_codex_model_catalog_text(catalog_path)
                .unwrap_or_default();
            serde_json::from_str(&text).unwrap_or(json!({"models": []}))
        } else {
            if active_catalog_path.is_none() {
                log::debug!(
                    "[models] stale guard: catalog not served (model_catalog_json not set to cc-switch catalog)"
                );
            }
            json!({"models": []})
        };
        return Ok(Json(codex_catalog_models_response(catalog)).into_response());
    }

    let external_api_profile = match external_openai_api::validate_request(&state.db, &headers) {
        Ok(profile) => profile,
        Err(err) => return Ok(external_openai_api_auth_error_response(err)),
    };
    let models = external_openai_api_models_response(&state, &external_api_profile)?;

    Ok(Json(models).into_response())
}

/// 从 cc-switch catalog 条目中提取模型 id，兼容 CLI 用的 `slug` 和 Desktop 用的 `model`。
fn codex_catalog_model_id(entry: &Value) -> Option<String> {
    entry
        .get("model")
        .or_else(|| entry.get("slug"))
        .or_else(|| entry.get("id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// 将 cc-switch catalog 扩展为同时兼容 raw catalog 和 OpenAI list 的响应。
fn codex_catalog_models_response(mut catalog: Value) -> Value {
    if let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) {
        models.retain(|model| model.get("enabled").and_then(Value::as_bool) != Some(false));
    }
    let mut ids = Vec::new();
    let mut entries = Vec::new();
    collect_string_array(&mut ids, catalog.get("models"));
    collect_model_objects(&mut entries, catalog.get("models"), |id, source| {
        Some(openai_model_entry_with_source(id, "cc-switch", source))
    });
    ids.sort();
    ids.dedup();
    entries.extend(
        ids.into_iter()
            .filter(|id| !id.trim().is_empty())
            .map(|id| openai_model_entry(&id, "cc-switch")),
    );
    let data = dedup_openai_model_entries(entries);

    if let Some(object) = catalog.as_object_mut() {
        object.insert("object".to_string(), json!("list"));
        object.insert("data".to_string(), Value::Array(data));
        if object
            .get("models")
            .and_then(|models| models.as_array())
            .is_none()
        {
            object.insert("models".to_string(), json!([]));
        }
        catalog
    } else {
        json!({
            "object": "list",
            "data": data,
            "models": []
        })
    }
}

/// 判断 `/v1/models` 调用方是否是 Codex 自身。
pub async fn handle_external_models(
    State(state): State<ProxyState>,
    mut headers: HeaderMap,
) -> Result<axum::response::Response, ProxyError> {
    mark_external_openai_headers(&mut headers);
    handle_models(State(state), headers).await
}

/// 判断请求是否应按 Codex 自身客户端处理。
///
/// 本地 15721 是 Codex takeover 的专用入口，Desktop 的 Responses 请求并不
/// 保证携带稳定的 User-Agent（部分版本甚至不带）。因此 User-Agent 不能是
/// 唯一的 Codex 信号；同时也不能把“完全没有身份头”的普通 OpenAI 请求默认
/// 放进本地 Codex 路径，否则会绕过 External API 鉴权。无 UA 的官方请求必须
/// 至少带有一个稳定的 Codex 指纹头（`originator`、session/thread、`x-codex-*`
/// 或 Responses 客户端头）。
fn is_codex_model_catalog_client(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(|user_agent| user_agent.to_ascii_lowercase().contains("codex"))
        .unwrap_or(false)
}

fn should_handle_as_codex_client(headers: &HeaderMap) -> bool {
    !headers.contains_key(FORCE_EXTERNAL_OPENAI_API_HEADER)
        && !external_openai_api::has_external_api_key(headers)
        && (is_codex_model_catalog_client(headers) || has_codex_client_fingerprint(headers))
}

/// Aggressive recovery drives the Desktop composer through CDP. Generic Codex
/// fingerprints are not sufficient because CLI and VS Code share this endpoint.
fn is_codex_desktop_request(headers: &HeaderMap) -> bool {
    fn is_desktop_identity(value: &str) -> bool {
        let value = value.trim().to_ascii_lowercase();
        value == "codex desktop"
            || value == "codex_chatgpt_desktop"
            || value.starts_with("codex desktop/")
            || value.starts_with("codex_chatgpt_desktop/")
    }

    headers
        .get_all("originator")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(is_desktop_identity)
        || headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(is_desktop_identity)
}

pub(super) fn is_verified_codex_desktop_request(headers: &HeaderMap) -> bool {
    should_handle_as_codex_client(headers) && is_codex_desktop_request(headers)
}

/// A request correlation ID is not a Desktop thread ID. Prefer explicit thread
/// identity over the router's broader session extraction fallbacks.
fn desktop_recovery_thread_id(headers: &HeaderMap) -> Option<String> {
    let nonempty = |value: &axum::http::HeaderValue| {
        value
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|value| value.len() > 10)
            .map(str::to_string)
    };
    headers
        .get("thread-id")
        .and_then(nonempty)
        .or_else(|| {
            headers
                .get("x-codex-window-id")
                .and_then(nonempty)
                .map(|value| {
                    value
                        .rsplit_once(':')
                        .map(|(thread_id, _)| thread_id.to_string())
                        .unwrap_or(value)
                })
                .filter(|value| value.len() > 10)
        })
        .or_else(|| headers.get("session-id").and_then(nonempty))
        .or_else(|| headers.get("session_id").and_then(nonempty))
}

fn desktop_recovery_identity(
    headers: &HeaderMap,
    body: &Value,
) -> Option<(String, Option<String>)> {
    if !is_verified_codex_desktop_request(headers) {
        return None;
    }
    let metadata = desktop_recovery_metadata(headers, body).ok()?;
    if let Some(thread_id) = desktop_recovery_thread_id(headers) {
        match metadata {
            // An explicit request/session identity that conflicts with the
            // structured Desktop turn metadata is not a usable parent-turn
            // proof. Do not downgrade it to a thread-only identity: that
            // would let a mismatched request publish a recovery candidate for
            // the wrong conversation.
            Some((metadata_thread, _)) if metadata_thread != thread_id => None,
            Some((_, turn)) => Some((thread_id, Some(turn))),
            None => Some((thread_id, None)),
        }
    } else {
        metadata.map(|(thread, turn)| (thread, Some(turn)))
    }
}

/// Inspect at most 64 KiB of a final JSON or HTTP error response while
/// forwarding the original body immediately.
fn observe_final_recovery_body(
    stream: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    context: TurnRecoveryContext,
    expected_bytes: Option<u64>,
    status: StatusCode,
    expects_json: bool,
) -> ByteStream {
    let tracked = track_turn(&context);
    Box::pin(async_stream::stream! {
        let _tracked = tracked;
        let mut stream = Box::pin(stream);
        let mut captured = Vec::new();
        let mut oversized = false;
        let mut received_bytes = 0_u64;
        let mut finished = false;
        while let Some(item) = stream.next().await {
            match &item {
                Ok(bytes) if !finished => {
                    received_bytes = received_bytes.saturating_add(bytes.len() as u64);
                    if !oversized {
                        if bytes.len() > MAX_RECOVERY_BODY_BYTES.saturating_sub(captured.len()) {
                            captured.clear();
                            oversized = true;
                        } else {
                            captured.extend_from_slice(bytes);
                        }
                    }
                    // HTTP framing can stop polling after the final data frame,
                    // without polling None. Classify before yielding that frame.
                    if expected_bytes == Some(received_bytes) {
                        observe_captured_recovery_body(&captured, oversized, &context, status, expects_json);
                        finished = true;
                    }
                }
                Err(_) if !finished => {
                    if status.is_success() && !oversized {
                        observe_final_turn_interruption(&context, "downstream_json_error");
                    } else {
                        // A read error can hide cancellation, pending, or a retry veto.
                        retire_uninspectable_response(&context);
                    }
                    finished = true;
                }
                _ => {}
            }
            yield item;
        }
        if !finished {
            if expected_bytes.is_some_and(|expected| expected != received_bytes) {
                // Framing ended before the complete error policy could be read.
                // Do not promote an otherwise parseable, but incomplete, prefix.
                retire_uninspectable_response(&context);
            } else {
                observe_captured_recovery_body(&captured, oversized, &context, status, expects_json);
            }
        }
    })
}

fn observe_captured_recovery_body(
    captured: &[u8],
    oversized: bool,
    context: &TurnRecoveryContext,
    status: StatusCode,
    expects_json: bool,
) {
    if oversized {
        // A hidden cancellation or unknown-outcome marker cannot be
        // distinguished from a definitive failure without bounded evidence.
        retire_uninspectable_response(context);
        return;
    }
    if !status.is_success() {
        apply_recovery_decision(
            context,
            final_http_recovery_decision(
                status.as_u16(),
                captured,
                expects_json,
                expects_json,
                "upstream_http_response_failed",
            ),
        );
        return;
    }
    match serde_json::from_slice::<Value>(captured) {
        Ok(value) => observe_responses_turn_json(&value, context),
        Err(error) if error.is_eof() => {
            observe_final_turn_interruption(context, "downstream_json_eof");
        }
        Err(_) => retire_uninspectable_response(context),
    }
}

/// In-process proof that the native Responses retry wrapper rebuilt this body
/// as SSE, even if its upstream media type was absent or mislabeled.
#[derive(Clone, Copy)]
struct RebuiltNativeCodexResponsesSse;

impl RebuiltNativeCodexResponsesSse {
    fn mark(mut response: axum::response::Response) -> axum::response::Response {
        response.extensions_mut().insert(Self);
        response
    }
}

/// An exact body size may come from a buffer, but it cannot override a
/// contradictory upstream length. Successful decoding strips entity headers;
/// a retained non-identity coding cannot be interpreted as terminal evidence.
fn inspectable_recovery_body_length(
    headers: &HeaderMap,
    exact_body_length: Option<u64>,
) -> Result<Option<u64>, ()> {
    use axum::http::header::CONTENT_LENGTH;

    if response_declares_event_stream(headers) || !response_has_identity_encoding(headers) {
        return Err(());
    }

    let mut expected_length = exact_body_length;
    for value in headers.get_all(CONTENT_LENGTH).iter() {
        let declared_length = value
            .to_str()
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or(())?;
        if expected_length.is_some_and(|expected| expected != declared_length) {
            return Err(());
        }
        expected_length = Some(declared_length);
    }
    Ok(expected_length)
}

/// Observe after response conversion, logging, and timeout handling. Otherwise
/// an outer idle timeout drops the provider observer as a cancelled request
/// before that observer can see the error returned to Desktop.
fn finalize_aggressive_recovery(
    result: Result<axum::response::Response, ProxyError>,
    recovery_context: Option<TurnRecoveryContext>,
    authoritative_http_decision: Option<RecoveryDecision>,
) -> Result<axum::response::Response, ProxyError> {
    let Some(context) = recovery_context else {
        return result;
    };
    if let Some(decision) = authoritative_http_decision {
        // The complete upstream error was captured after final forwarding, but
        // before an adapter could replace its error policy. Apply it once, now.
        apply_recovery_decision(&context, decision);
        return result;
    }

    match result {
        Ok(response)
            if response.status().is_success()
                && (response
                    .extensions()
                    .get::<RebuiltNativeCodexResponsesSse>()
                    .is_some()
                    || response_declares_event_stream(response.headers())) =>
        {
            let (parts, body) = response.into_parts();
            let stream = body
                .into_data_stream()
                .map(|item| item.map_err(std::io::Error::other));
            // Safe/Off still observes terminal failures without reserving
            // automatic recovery; the ledger enforces the zero budget.
            let stream = observe_responses_turn_stream(stream, context);
            Ok(axum::response::Response::from_parts(
                parts,
                axum::body::Body::from_stream(stream),
            ))
        }
        Ok(response)
            if response.status().is_client_error()
                || response.status().is_server_error()
                || (response.status().is_success()
                    && !matches!(
                        response.status(),
                        StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT
                    )
                    && response_declares_json(response.headers())) =>
        {
            let (parts, body) = response.into_parts();
            let status = parts.status;
            let expects_json = response_declares_json(&parts.headers);
            let Ok(expected_bytes) = inspectable_recovery_body_length(
                &parts.headers,
                http_body::Body::size_hint(&body).exact(),
            ) else {
                retire_uninspectable_response(&context);
                return Ok(axum::response::Response::from_parts(parts, body));
            };
            if expected_bytes == Some(0) {
                // HTTP framing can skip an empty body. Observe this before
                // handing the response to Hyper.
                observe_captured_recovery_body(&[], false, &context, status, expects_json);
                return Ok(axum::response::Response::from_parts(parts, body));
            }
            let stream = body
                .into_data_stream()
                .map(|item| item.map_err(std::io::Error::other));
            let stream =
                observe_final_recovery_body(stream, context, expected_bytes, status, expects_json);
            Ok(axum::response::Response::from_parts(
                parts,
                axum::body::Body::from_stream(stream),
            ))
        }
        Ok(response) => {
            retire_uninspectable_response(&context);
            Ok(response)
        }
        Err(error) => {
            handle_recovery_forward_error(context, &error, "response_processing_failed");
            Err(error)
        }
    }
}

/// Recognize only literal continue for conservative budget retention. Text is
/// never proof of automatic/owner provenance or authorization. An unregistered
/// manual continue is still a new user action and invalidates old view epochs.
fn request_is_literal_continue(body: &Value) -> bool {
    // Tool results and assistant items can follow CCSM's injected user turn.
    // They are transport bookkeeping, so find the most recent actual user
    // message instead of requiring it to be the final array element.
    let Some(item) = body
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        })
    else {
        return false;
    };

    match item.get("content") {
        Some(Value::String(text)) => text == "continue",
        Some(Value::Array(parts)) if parts.len() == 1 => {
            let part = &parts[0];
            part.get("type").and_then(Value::as_str) == Some("input_text")
                && part.get("text").and_then(Value::as_str) == Some("continue")
        }
        _ => false,
    }
}

// Keep request-turn bookkeeping at the boundary where the original Desktop
// input is still available, before any history enrichment or conversion.
fn begin_recovery_request(thread_id: &str, body: &Value) {
    let preserve_spent_budget = request_is_literal_continue(body);
    let has_user_input = match body.get("input") {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(items)) => items
            .iter()
            .rev()
            .find(|item| item.get("role").and_then(Value::as_str) == Some("user"))
            .is_some_and(|item| match item.get("content") {
                Some(Value::String(text)) => !text.trim().is_empty(),
                Some(Value::Array(parts)) => !parts.is_empty(),
                _ => false,
            }),
        _ => false,
    };
    // Codex can send only previous_response_id + function_call_output after a
    // tool step. Absence of a user message is not evidence of a new user turn:
    // preserve the existing attempt budget instead of granting fresh retries.
    // Unknown/empty input also cannot prove that the user started a new turn.
    if has_user_input {
        // Charge automatic transactions at durable native precommit, not when
        // a potentially concurrent manual continue arrives at this boundary.
        begin_turn(thread_id, preserve_spent_budget);
    }
}

fn has_codex_client_fingerprint(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let key = name.as_str();
        matches!(
            key,
            "originator"
                | "session_id"
                | "session-id"
                | "thread-id"
                | "conversation_id"
                | "chatgpt-account-id"
                | "x-openai-subagent"
                | "x-client-request-id"
                | "openai-beta"
                | "openai-organization"
                | "openai-project"
        ) || key.starts_with("x-stainless-")
            || key.starts_with("x-codex-")
    })
}

fn codex_request_classification_fields(headers: &HeaderMap) -> Vec<(&'static str, String)> {
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let has_user_agent = !user_agent.is_empty();
    let user_agent_contains_codex = user_agent.to_ascii_lowercase().contains("codex");
    let has_external_api_key = external_openai_api::has_external_api_key(headers);
    let force_external_marker = headers.contains_key(FORCE_EXTERNAL_OPENAI_API_HEADER);
    let selected_path = if should_handle_as_codex_client(headers) {
        "codex"
    } else {
        "external_openai_api"
    };

    vec![
        ("has_user_agent", has_user_agent.to_string()),
        (
            "user_agent_contains_codex",
            user_agent_contains_codex.to_string(),
        ),
        ("has_external_api_key", has_external_api_key.to_string()),
        ("force_external_marker", force_external_marker.to_string()),
        ("selected_path", selected_path.to_string()),
    ]
}

fn mark_external_openai_headers(headers: &mut HeaderMap) {
    headers.insert(
        FORCE_EXTERNAL_OPENAI_API_HEADER,
        HeaderValue::from_static("1"),
    );
}

/// 处理 Codex Responses WebSocket 探测请求。
///
/// Codex 在部分版本会优先尝试用 WebSocket 访问 `/responses`。多路由需要读取
/// `response.create` 里的 model 后才能决定真实上游，但一旦 WebSocket 握手成功，
/// 代理就不能再返回真正的 HTTP 426；此前在协议内伪造 426 事件再正常关闭，会被
/// 当前 Codex 视为 `Connection closed normally`。因此这里无论是否带 Upgrade
/// 头，都直接返回 HTTP 426，让客户端回退到已验证的 HTTP Responses 链路。
pub async fn handle_responses_websocket() -> axum::response::Response {
    handle_responses_websocket_fallback().await
}

/// 告诉 Codex 客户端本地代理不接管 Responses WebSocket，应该改走 HTTP Responses。
pub async fn handle_responses_websocket_fallback() -> axum::response::Response {
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(json!({
            "error": {
                "message": "CC Switch local proxy does not expose Responses WebSocket; use HTTP Responses instead.",
                "type": "cc_switch_websocket_not_supported",
                "code": "responses_websocket_not_supported"
            }
        })),
    )
        .into_response()
}

// ============================================================================
// Claude API 处理器（包含格式转换逻辑）
// ============================================================================

/// 处理 /v1/messages 请求（Claude API）
///
/// Claude 处理器包含独特的格式转换逻辑：
/// - 过去用于 OpenRouter 的 OpenAI Chat Completions 兼容接口（Anthropic ↔ OpenAI 转换）
/// - 现在 OpenRouter 已推出 Claude Code 兼容接口，默认不再启用该转换（逻辑保留以备回退）
pub async fn handle_messages(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_messages_for_app(state, request, AppType::Claude, "Claude", "claude", None).await
}

pub async fn handle_claude_desktop_messages(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    validate_claude_desktop_gateway_auth(&state, request.headers())?;
    handle_messages_for_app(
        state,
        request,
        AppType::ClaudeDesktop,
        "Claude Desktop",
        "claude-desktop",
        Some("/claude-desktop"),
    )
    .await
}

pub async fn handle_claude_desktop_models(
    State(state): State<ProxyState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Value>, ProxyError> {
    validate_claude_desktop_gateway_auth(&state, &headers)?;
    let providers = state
        .provider_router
        .select_providers("claude-desktop")
        .await
        .map_err(|e| ProxyError::DatabaseError(e.to_string()))?;
    let provider = providers.first().ok_or(ProxyError::NoAvailableProvider)?;
    let response = crate::claude_desktop_config::model_list_response(provider)
        .map_err(|e| ProxyError::ConfigError(e.to_string()))?;
    Ok(Json(response))
}

async fn handle_messages_for_app(
    state: ProxyState,
    request: axum::extract::Request,
    app_type: AppType,
    tag: &'static str,
    app_type_str: &'static str,
    strip_prefix: Option<&'static str>,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(body).await?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let mut body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;
    let raw_endpoint = uri
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str())
        .unwrap_or(uri.path());
    let endpoint = strip_prefix
        .and_then(|prefix| raw_endpoint.strip_prefix(prefix))
        .unwrap_or(raw_endpoint);

    let mut role_provider = None;
    if let Some(route) = orchestration_runtime::resolve_route(
        &state
            .db
            .get_orchestration_settings()
            .map_err(|e| ProxyError::DatabaseError(e.to_string()))?,
        app_type_str,
        body.get("model").and_then(Value::as_str).unwrap_or(""),
    )? {
        match route {
            Route::Profile(profile) => {
                return orchestration_runtime::run_profile(
                    &state,
                    profile,
                    orchestration_runtime::ClientRequest {
                        body: &body,
                        headers: &headers,
                        app: &app_type,
                        app_type: app_type_str,
                        endpoint,
                        is_stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
                    },
                )
                .await;
            }
            Route::Role(profile, role) => {
                if role.app_type != ModelApp::Claude {
                    return Err(ProxyError::ConfigError(
                        "This orchestration role belongs to a different protocol".into(),
                    ));
                }
                role_provider = Some(orchestration_runtime::provider_for_role(&state, &role)?);
                body["model"] = Value::String(role.model);
                let _ = profile;
            }
        }
    }

    let mut ctx = if let Some(provider) = role_provider {
        RequestContext::new_with_provider(
            &state,
            &body,
            &headers,
            app_type.clone(),
            tag,
            app_type_str,
            provider,
        )
        .await?
    } else {
        RequestContext::new(&state, &body, &headers, app_type.clone(), tag, app_type_str).await?
    };

    let is_stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);

    // 转发请求
    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry(
            &app_type,
            method,
            endpoint,
            body.clone(),
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    let stream_reconnect = result.stream_reconnect.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    let api_format = result
        .claude_api_format
        .as_deref()
        .unwrap_or_else(|| get_claude_api_format(&ctx.provider))
        .to_string();
    let response = result.response;

    // 检查是否需要格式转换（OpenRouter 等中转服务）
    let adapter = get_adapter(&app_type);
    let needs_transform = adapter.needs_transform(&ctx.provider);

    // Claude 特有：格式转换处理
    if needs_transform {
        return handle_claude_transform(
            response,
            &ctx,
            &state,
            &body,
            is_stream,
            &api_format,
            connection_guard,
            stream_reconnect,
        )
        .await;
    }

    // 通用响应处理（透传模式）
    process_response(
        response,
        &ctx,
        &state,
        &CLAUDE_PARSER_CONFIG,
        connection_guard,
    )
    .await
}

fn validate_claude_desktop_gateway_auth(
    state: &ProxyState,
    headers: &axum::http::HeaderMap,
) -> Result<(), ProxyError> {
    let expected = crate::claude_desktop_config::get_or_create_gateway_token(state.db.as_ref())
        .map_err(|e| ProxyError::AuthError(e.to_string()))?;
    let Some(value) = headers.get(axum::http::header::AUTHORIZATION) else {
        return Err(ProxyError::AuthError(
            "Claude Desktop gateway 缺少 Authorization 头".to_string(),
        ));
    };
    let value = value
        .to_str()
        .map_err(|_| ProxyError::AuthError("Authorization 头格式无效".to_string()))?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .unwrap_or("")
        .trim();
    if token != expected {
        return Err(ProxyError::AuthError(
            "Claude Desktop gateway token 无效".to_string(),
        ));
    }
    Ok(())
}

/// Claude 格式转换处理（独有逻辑）
///
/// 支持 OpenAI Chat Completions 和 Responses API 两种格式的转换
struct ClaudeUsageLog {
    model: String,
    request_model: String,
    outbound_model: String,
    app_type: &'static str,
    provider_id: String,
    session_id: String,
    usage: TokenUsage,
    latency_ms: u64,
    status_code: u16,
    is_streaming: bool,
}

fn prepare_claude_usage_log(
    ctx: &RequestContext,
    response: &Value,
    status_code: u16,
    is_streaming: bool,
) -> Option<ClaudeUsageLog> {
    let usage =
        TokenUsage::from_claude_response(response).filter(TokenUsage::has_billable_tokens)?;

    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .or_else(|| ctx.outbound_model.clone())
        .unwrap_or_else(|| ctx.request_model.clone());

    Some(ClaudeUsageLog {
        model,
        request_model: ctx.request_model.clone(),
        outbound_model: ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone()),
        app_type: ctx.app_type_str,
        provider_id: ctx.provider.id.clone(),
        session_id: ctx.session_id.clone(),
        usage,
        latency_ms: ctx.latency_ms(),
        status_code,
        is_streaming,
    })
}

async fn write_claude_usage_log(state: &ProxyState, log: ClaudeUsageLog) {
    log_usage(
        state,
        &log.provider_id,
        log.app_type,
        &log.model,
        &log.request_model,
        &log.outbound_model,
        log.usage,
        log.latency_ms,
        None,
        log.is_streaming,
        log.status_code,
        Some(log.session_id),
    )
    .await;
}

fn spawn_claude_usage_log(
    state: &ProxyState,
    ctx: &RequestContext,
    response: &Value,
    status_code: u16,
    is_streaming: bool,
) {
    if !usage_logging_enabled(state) {
        return;
    }
    let Some(log) = prepare_claude_usage_log(ctx, response, status_code, is_streaming) else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        write_claude_usage_log(&state, log).await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_claude_transform(
    response: super::hyper_client::ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    original_body: &Value,
    is_stream: bool,
    api_format: &str,
    connection_guard: Option<ActiveConnectionGuard>,
    stream_reconnect: Option<StreamReconnector>,
) -> Result<axum::response::Response, ProxyError> {
    let status = response.status();
    let is_codex_oauth = ctx
        .provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth");
    // Codex OAuth 会把 openai_responses 响应强制升级为 SSE，即使客户端发的是 stream:false。
    // should_use_claude_transform_streaming 默认会把这个组合路由到流式转换器——虽然能避免
    // JSON parse 报 422，但会让非流客户端收到 text/event-stream，违反 Anthropic 非流语义。
    // 这里为这个特定组合打开 override：把上游 SSE 聚合成 Anthropic JSON 回给客户端，其它
    // 场景（任意上游 is_sse、非 Codex OAuth 等）仍沿用原有流式兜底。
    let aggregate_codex_oauth_responses_sse =
        !is_stream && is_codex_oauth && api_format == "openai_responses";
    let use_streaming = if aggregate_codex_oauth_responses_sse {
        false
    } else {
        should_use_claude_transform_streaming(
            is_stream,
            response.is_sse(),
            api_format,
            is_codex_oauth,
        )
    };
    let tool_schema_hints = transform_gemini::extract_anthropic_tool_schema_hints(original_body);
    let tool_schema_hints = (!tool_schema_hints.is_empty()).then_some(tool_schema_hints);
    let hosted_web_search_name =
        transform_responses::anthropic_web_search_tool_name(original_body).map(str::to_string);
    let hosted_web_search_max_uses =
        transform_responses::anthropic_web_search_max_uses(original_body);

    if use_streaming {
        // 根据 api_format 选择流式转换器
        let stream = response.bytes_stream();
        let sse_stream: Box<
            dyn futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin,
        > = if api_format == "openai_responses" {
            // Responses 上游会在提交后中途掐断 SSE；带重连工厂的包装器在下游
            // 尚未收到实质内容时自动重试（上限 5 次），其余场景行为不变。
            if hosted_web_search_name.is_none() && hosted_web_search_max_uses.is_none() {
                Box::new(Box::pin(
                    create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context(
                        Box::pin(stream),
                        stream_reconnect,
                        None,
                        None,
                        Some(StreamLogContext {
                            request_trace: ctx.request_health_trace.clone(),
                            session_id: ctx.session_id.clone(),
                            model: ctx
                                .outbound_model
                                .clone()
                                .unwrap_or_else(|| ctx.request_model.clone()),
                            provider_id: ctx.provider.id.clone(),
                        }),
                    ),
                ))
            } else {
                Box::new(Box::pin(
                    create_resilient_anthropic_sse_stream_from_responses_with_web_search_options_and_context(
                        Box::pin(stream),
                        stream_reconnect,
                        hosted_web_search_name.clone(),
                        hosted_web_search_max_uses,
                        Some(StreamLogContext {
                            request_trace: ctx.request_health_trace.clone(),
                            session_id: ctx.session_id.clone(),
                            model: ctx
                                .outbound_model
                                .clone()
                                .unwrap_or_else(|| ctx.request_model.clone()),
                            provider_id: ctx.provider.id.clone(),
                        }),
                    ),
                ))
            }
        } else if api_format == "gemini_native" {
            Box::new(Box::pin(create_anthropic_sse_stream_from_gemini(
                stream,
                Some(state.gemini_shadow.clone()),
                Some(ctx.provider.id.clone()),
                Some(ctx.session_id.clone()),
                tool_schema_hints.clone(),
            )))
        } else {
            Box::new(Box::pin(create_anthropic_sse_stream(stream)))
        };

        // 创建使用量收集器；关闭 usage logging 时不要再解析转换后的 SSE。
        let usage_collector =
            create_transformed_usage_collector(ctx, state, status.as_u16(), &CLAUDE_PARSER_CONFIG);

        // 获取流式超时配置
        let timeout_config = ctx.streaming_timeout_config();

        let logged_stream = create_logged_passthrough_stream(
            sse_stream,
            "Claude/OpenRouter",
            usage_collector,
            timeout_config,
            connection_guard,
        );

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "Content-Type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "Cache-Control",
            axum::http::HeaderValue::from_static("no-cache"),
        );

        let body = axum::body::Body::from_stream(logged_stream);
        return Ok((headers, body).into_response());
    }

    // 非流式响应转换 (OpenAI/Responses → Anthropic)
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let enforce_web_search_limit_while_aggregating =
        aggregate_codex_oauth_responses_sse && hosted_web_search_max_uses.is_some();
    let (mut response_headers, direct_anthropic_response, upstream_response) =
        if enforce_web_search_limit_while_aggregating {
            if let Some(encoding) = get_content_encoding(response.headers()) {
                return Err(ProxyError::TransformError(format!(
                    "Cannot enforce Anthropic WebSearch max_uses on a compressed Codex SSE response ({encoding})"
                )));
            }
            let headers = response.headers().clone();
            let message = responses_sse_stream_to_anthropic_message(
                response.bytes_stream(),
                hosted_web_search_name.clone(),
                hosted_web_search_max_uses,
                body_timeout,
            )
            .await?;
            (headers, Some(message), None)
        } else {
            let (headers, _status, body_bytes) =
                read_decoded_body(response, ctx.tag, body_timeout).await?;
            let body_str = String::from_utf8_lossy(&body_bytes);
            let value = if aggregate_codex_oauth_responses_sse {
                responses_sse_to_response_value(&body_str)?
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(value) => value,
                    // 兜底嗅探（#2234）：部分网关对 stream:false 强制返回 SSE 体，却把
                    // Content-Type 标成 application/json 等，is_sse() 的 header 检查失效。
                    // 此时按 SSE 聚合成单个 JSON 再走既有非流转换器，客户端仍收到
                    // Anthropic JSON，非流语义不变。gemini_native 暂无聚合器，落诊断错误。
                    Err(_) if body_looks_like_sse(&body_str) && api_format != "gemini_native" => {
                        log::warn!(
                    "[Claude] 上游对非流请求返回未标记的 SSE 体（api_format={api_format}），按 SSE 聚合兜底"
                );
                        let aggregated = if api_format == "openai_responses" {
                            responses_sse_to_response_value(&body_str)
                        } else {
                            chat_sse_to_response_value(&body_str)
                        };
                        // 聚合也失败时：服务端日志只记录长度，并给客户端错误附带同款
                        // 现场诊断（content-type/body 分类），否则命中嗅探臂的用户只拿到
                        // 裸聚合错误、丢失非嗅探臂已有的诊断增强（C7）
                        aggregated.map_err(|e| {
                            log::error!(
                                "[Claude] SSE 聚合兜底失败: {e}, body_bytes={}",
                                body_bytes.len()
                            );
                            aggregate_fallback_error(e, &headers, &body_str)
                        })?
                    }
                    Err(e) => {
                        log::error!(
                            "[Claude] 解析上游响应失败: {e}, body_bytes={}",
                            body_bytes.len()
                        );
                        return Err(upstream_body_parse_error(
                            "Failed to parse upstream response",
                            &e,
                            &headers,
                            &body_str,
                        ));
                    }
                }
            };
            (headers, None, Some(value))
        };

    // Preserve raw Responses usage so a post-upstream conversion failure still
    // records the tokens already consumed by the successful upstream request.
    let raw_usage_response = (api_format == "openai_responses")
        .then_some(upstream_response.as_ref())
        .flatten()
        .map(|upstream_response| {
            json!({
                "id": upstream_response.get("id").cloned().unwrap_or(Value::Null),
                "model": upstream_response.get("model").cloned().unwrap_or(Value::Null),
                "usage": transform_responses::build_anthropic_usage_from_responses(
                    upstream_response.get("usage")
                )
            })
        });

    // 根据 api_format 选择非流式转换器
    let transform_result = if let Some(response) = direct_anthropic_response {
        Ok(response)
    } else if api_format == "openai_responses" {
        transform_responses::responses_to_anthropic_with_web_search_options(
            upstream_response.expect("upstream response is present without direct transform"),
            hosted_web_search_name.as_deref(),
            hosted_web_search_max_uses,
        )
    } else if api_format == "gemini_native" {
        transform_gemini::gemini_to_anthropic_with_shadow_and_hints(
            upstream_response.expect("upstream response is present without direct transform"),
            Some(state.gemini_shadow.as_ref()),
            Some(&ctx.provider.id),
            Some(&ctx.session_id),
            tool_schema_hints.as_ref(),
        )
    } else {
        transform::openai_to_anthropic(
            upstream_response.expect("upstream response is present without direct transform"),
        )
    };
    let anthropic_response = match transform_result {
        Ok(response) => response,
        Err(error) => {
            log::error!("[Claude] 转换响应失败: {error}");
            if usage_logging_enabled(state) {
                if let Some(log) = raw_usage_response.as_ref().and_then(|response| {
                    prepare_claude_usage_log(ctx, response, status.as_u16(), false)
                }) {
                    // The upstream request already succeeded and consumed tokens. Persist
                    // usage before returning the terminal transform error to the client.
                    write_claude_usage_log(state, log).await;
                }
            }
            return Err(error);
        }
    };

    // 记录使用量
    // 全 0 usage 不落账（对齐 Codex 流式收集器的 skip）：SSE 聚合兜底救回的流
    // 在上游缺 stream_options.include_usage 时没有 usage，写入只会产生无意义空行
    spawn_claude_usage_log(state, ctx, &anthropic_response, status.as_u16(), false);

    // 构建响应
    let mut builder = axum::response::Response::builder().status(status);
    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    // Builder::header 是 append 语义；不先 remove 会和上游 Content-Type 双发。
    response_headers.remove(axum::http::header::CONTENT_TYPE);

    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }

    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );

    let response_body = serde_json::to_vec(&anthropic_response).map_err(|e| {
        log::error!("[Claude] 序列化响应失败: {e}");
        ProxyError::TransformError(format!("Failed to serialize response: {e}"))
    })?;

    let body = axum::body::Body::from(response_body);
    builder.body(body).map_err(|e| {
        log::error!("[Claude] 构建响应失败: {e}");
        ProxyError::Internal(format!("Failed to build response: {e}"))
    })
}

fn endpoint_with_query(uri: &axum::http::Uri, endpoint: &str) -> String {
    match uri.query() {
        Some(query) => format!("{endpoint}?{query}"),
        None => endpoint.to_string(),
    }
}

/// Codex 客户端（尤其 Desktop 登录态）可能对请求体启用 zstd 压缩，使得后续
/// `serde_json::from_slice` 直接解析失败。这里在解析前解压，并剥掉已失真的实体头
/// （content-encoding / content-length / transfer-encoding）——转发层会基于解压后的
/// 明文 JSON 重新生成正确的头。
fn decode_codex_request_body(
    headers: &mut axum::http::HeaderMap,
    body_bytes: Bytes,
) -> Result<Bytes, ProxyError> {
    decode_codex_request_body_with_limit(headers, body_bytes, MAX_REQUEST_BODY_BYTES)
}

fn decode_codex_request_body_with_limit(
    headers: &mut axum::http::HeaderMap,
    body_bytes: Bytes,
    max_decoded_bytes: usize,
) -> Result<Bytes, ProxyError> {
    let Some(encoding) = get_content_encoding(headers) else {
        return Ok(body_bytes);
    };

    if !is_supported_content_encoding(&encoding) {
        return Err(ProxyError::InvalidRequest(format!(
            "Unsupported request content-encoding: {encoding}"
        )));
    }

    log::debug!("[Codex] 解压请求体: content-encoding={encoding}");
    let decompressed = match decompress_body_with_limit(&encoding, &body_bytes, max_decoded_bytes) {
        Ok(Some(decompressed)) => decompressed,
        // is_supported_content_encoding 已确保编码受支持，正常不会返回 None；
        // 防御性兜底：宁可报错，也不能把压缩字节当 JSON 透传下去。
        Ok(None) => {
            return Err(ProxyError::InvalidRequest(format!(
                "Unsupported request content-encoding: {encoding}"
            )));
        }
        Err(e) => {
            log::warn!("[Codex] 请求体解压失败 ({encoding}): {e}");
            return Err(ProxyError::InvalidRequest(format!(
                "Failed to decompress request body ({encoding}): {e}"
            )));
        }
    };

    headers.remove(axum::http::header::CONTENT_ENCODING);
    headers.remove(axum::http::header::CONTENT_LENGTH);
    headers.remove(axum::http::header::TRANSFER_ENCODING);

    Ok(Bytes::from(decompressed))
}

/// Snapshot a native Codex caller's entity preference before decoding removes
/// Content-Encoding. Store it only after decoding succeeds, so malformed or
/// unsupported encodings cannot influence forwarding.
fn codex_inbound_encoding_preference(
    app_type: &AppType,
    headers: &axum::http::HeaderMap,
) -> Option<CodexInboundEncoding> {
    if *app_type != AppType::Codex || !should_handle_as_codex_client(headers) {
        return None;
    }
    Some(if get_content_encoding(headers).is_some() {
        CodexInboundEncoding::Compressed
    } else {
        CodexInboundEncoding::Plain
    })
}

fn decode_and_record_codex_inbound_encoding(
    app_type: &AppType,
    headers: &mut axum::http::HeaderMap,
    body_bytes: Bytes,
    extensions: &mut axum::http::Extensions,
) -> Result<Bytes, ProxyError> {
    let preference = codex_inbound_encoding_preference(app_type, headers);
    let decoded = decode_codex_request_body(headers, body_bytes)?;
    if let Some(preference) = preference {
        extensions.insert(preference);
    }
    Ok(decoded)
}

// ============================================================================
// Codex API 处理器
// ============================================================================

/// 处理 /v1/chat/completions 请求（OpenAI Chat Completions API - Codex CLI）
pub async fn handle_chat_completions(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let mut headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    let body_bytes = decode_codex_request_body(&mut headers, body_bytes)?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let mut body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let is_external_openai_client = !should_handle_as_codex_client(&headers);
    let external_api_profile = if is_external_openai_client {
        let profile = match external_openai_api::validate_request(&state.db, &headers) {
            Ok(profile) => profile,
            Err(err) => return Ok(external_openai_api_auth_error_response(err)),
        };
        let requested_model = request_model_from_body(&body);
        if requested_model.starts_with(PROFILE_PREFIX) || requested_model.starts_with(ROLE_PREFIX) {
            return Ok(external_openai_api_route_error_response(&requested_model));
        }
        Some(profile)
    } else {
        None
    };
    let mut role_provider = None;
    if !is_external_openai_client {
        if let Some(route) = orchestration_runtime::resolve_route(
            &state
                .db
                .get_orchestration_settings()
                .map_err(|e| ProxyError::DatabaseError(e.to_string()))?,
            "codex",
            body.get("model").and_then(Value::as_str).unwrap_or(""),
        )? {
            match route {
                Route::Profile(profile) => {
                    let endpoint = endpoint_with_query(&uri, "/chat/completions");
                    return orchestration_runtime::run_profile(
                        &state,
                        profile,
                        orchestration_runtime::ClientRequest {
                            body: &body,
                            headers: &headers,
                            app: &AppType::Codex,
                            app_type: "codex",
                            endpoint: &endpoint,
                            is_stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
                        },
                    )
                    .await;
                }
                Route::Role(profile, role) => {
                    if role.app_type != ModelApp::Codex {
                        return Err(ProxyError::ConfigError(
                            "This orchestration role belongs to a different protocol".into(),
                        ));
                    }
                    role_provider = Some(orchestration_runtime::provider_for_role(&state, &role)?);
                    body["model"] = Value::String(role.model);
                    let _ = profile;
                }
            }
        }
    }

    let mut ctx = if is_external_openai_client {
        if let Some(provider) = role_provider {
            RequestContext::new_with_provider(
                &state,
                &body,
                &headers,
                AppType::Codex,
                "Codex",
                "codex",
                provider,
            )
            .await?
        } else {
            let external_api_profile = external_api_profile
                .as_ref()
                .expect("external API profile validated before routing");
            let provider = match resolve_external_openai_compatible_provider(
                &state,
                &body,
                external_api_profile,
            )? {
                Some(provider) => provider,
                None => {
                    return Ok(external_openai_api_route_error_response(
                        &request_model_from_body(&body),
                    ))
                }
            };
            RequestContext::new_with_provider(
                &state,
                &body,
                &headers,
                AppType::Codex,
                "Codex",
                "codex",
                provider,
            )
            .await?
        }
    } else if let Some(provider) = role_provider {
        RequestContext::new_with_provider(
            &state,
            &body,
            &headers,
            AppType::Codex,
            "Codex",
            "codex",
            provider,
        )
        .await?
    } else {
        RequestContext::new(&state, &body, &headers, AppType::Codex, "Codex", "codex").await?
    };

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let codex_chat_to_responses = ctx.provider.is_codex_oauth();
    let endpoint = if codex_chat_to_responses {
        endpoint_with_query(&uri, "/responses")
    } else {
        endpoint_with_query(&uri, "/chat/completions")
    };
    let outbound_body = if codex_chat_to_responses {
        openai_compat::chat_completions_request_to_codex_responses(body)?
    } else {
        body
    };
    if is_external_openai_client && codex_chat_to_responses {
        log_external_codex_unicode_probe(&ctx, &outbound_body);
    }

    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            method,
            &endpoint,
            outbound_body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            if codex_chat_to_responses {
                return build_chat_proxy_error_response(&ctx, &endpoint, &err.error);
            }
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    let stream_reconnect = result.stream_reconnect.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    let response = result.response;

    if codex_chat_to_responses {
        return handle_codex_responses_to_chat_transform(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            &ctx,
            &state,
            is_stream,
            connection_guard,
        )
        .await;
    }

    // Direct OpenAI-compatible Chat streams must be retried before the generic
    // response processor consumes the body. The forwarder has already captured
    // the finalized replay payload, so this wrapper only changes the stream
    // lifecycle and leaves usage logging/connection ownership intact.
    let response = if is_stream && response.status().is_success() && !response.is_json() {
        let status = response.status();
        let response_headers = response.headers().clone();
        let stream = create_resilient_chat_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            Some(StreamLogContext {
                request_trace: ctx.request_health_trace.clone(),
                session_id: ctx.session_id.clone(),
                model: ctx
                    .outbound_model
                    .clone()
                    .unwrap_or_else(|| ctx.request_model.clone()),
                provider_id: ctx.provider.id.clone(),
            }),
        );
        super::hyper_client::ProxyResponse::streamed(status, response_headers, stream)
    } else {
        response
    };

    process_response_with_stream_hint(
        response,
        &ctx,
        &state,
        &OPENAI_PARSER_CONFIG,
        connection_guard,
        is_stream,
    )
    .await
}

/// 为第三方 Agent OpenAI-compatible API 解析本次请求的后端 provider。
pub async fn handle_external_chat_completions(
    State(state): State<ProxyState>,
    mut request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    mark_external_openai_headers(request.headers_mut());
    handle_chat_completions(State(state), request).await
}

/// 处理 `/v1/images/generations` 请求。
///
/// Codex Desktop 的内置 Image Gen 不走 `/v1/responses` hosted tool 链路，而是
/// 直接调用 OpenAI Images API。这里补齐本地代理入口：普通 OpenAI-compatible
/// 上游按原样透传；当当前 Codex provider 是 MultiRouter 且能解析到官方 OAuth
/// route 时，优先把图片请求送到官方 ChatGPT/Codex 图像端点，避免被文本 route
/// 的模型映射误写成 `gpt-5.5` 这类非图像模型。
pub async fn handle_image_generations(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let mut headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    let body_bytes = decode_codex_request_body(&mut headers, body_bytes)?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let is_external_openai_client = !should_handle_as_codex_client(&headers);
    let mut ctx = if is_external_openai_client {
        let external_api_profile = match external_openai_api::validate_request(&state.db, &headers)
        {
            Ok(profile) => profile,
            Err(err) => return Ok(external_openai_api_auth_error_response(err)),
        };
        let provider = match resolve_external_openai_compatible_provider(
            &state,
            &body,
            &external_api_profile,
        )? {
            Some(provider) => provider,
            None => {
                return Ok(external_openai_api_route_error_response(
                    &request_model_from_body(&body),
                ))
            }
        };
        RequestContext::new_with_provider(
            &state,
            &body,
            &headers,
            AppType::Codex,
            "Codex",
            "codex",
            provider,
        )
        .await?
    } else {
        RequestContext::new(&state, &body, &headers, AppType::Codex, "Codex", "codex").await?
    };

    let endpoint = endpoint_with_query(&uri, "/images/generations");
    let image_provider = resolve_codex_image_generation_provider(&state, &ctx.provider, &body)?;
    let use_raw_images = !is_external_openai_client && image_provider.is_some();
    let (body, body_bytes) = match image_provider.as_ref().filter(|_| use_raw_images) {
        Some(provider) => prepare_codex_image_generation_payload(provider, body, body_bytes)?,
        None => (body, body_bytes),
    };
    let providers = image_provider
        .map(|provider| vec![provider])
        .unwrap_or_else(|| ctx.get_providers());

    let forwarder = ctx.create_forwarder(&state);
    // Official Images requests must not inherit the text route's model rewriting.
    let result = if use_raw_images {
        forwarder
            .forward_raw_with_retry(
                &AppType::Codex,
                method,
                &endpoint,
                body,
                body_bytes,
                headers,
                extensions,
                providers,
            )
            .await
    } else {
        forwarder
            .forward_with_retry(
                &AppType::Codex,
                method,
                &endpoint,
                body,
                headers,
                extensions,
                providers,
            )
            .await
    };
    let mut result = match result {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, false, &err.error);
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    process_response(
        result.response,
        &ctx,
        &state,
        &OPENAI_PARSER_CONFIG,
        connection_guard,
    )
    .await
}

/// 处理第三方 OpenAI-compatible API 的图片生成请求。
///
/// 该入口只负责把请求标记为外部 API 调用，鉴权、后端选择和实际转发统一复用
/// `handle_image_generations`，保证内置 Codex 与第三方 Agent 的行为一致。
pub async fn handle_external_image_generations(
    State(state): State<ProxyState>,
    mut request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    mark_external_openai_headers(request.headers_mut());
    handle_image_generations(State(state), request).await
}

/// 为 Codex 图片生成请求选择更合适的官方 OAuth provider。
///
/// 返回 `None` 表示沿用正常 provider 链。只有当前 provider 自身就是 official
/// OAuth，或 MultiRouter 中能明确物化出 official OAuth route 时，才覆盖本次
/// 请求的 provider 列表；这样不会把普通第三方 Images API 请求硬改到官方。
fn resolve_codex_image_generation_provider(
    state: &ProxyState,
    provider: &crate::provider::Provider,
    body: &Value,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    if provider_is_codex_image_generation_oauth_target(provider) {
        return prepare_codex_image_generation_provider(provider.clone(), body).map(Some);
    }

    if !codex_provider_has_routing_config(provider) {
        return Ok(None);
    }
    if codex_provider_has_v2_routing(provider) {
        return resolve_codex_v2_image_generation_provider(state, provider, body);
    }

    let request_model = body
        .get("model")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty());
    for model in codex_image_generation_route_probe_models(provider, request_model) {
        let probe_body = json!({"model": model});
        let Some(route_provider) =
            super::providers::resolve_codex_model_routed_provider(provider, &probe_body)
        else {
            continue;
        };
        let candidate = materialize_codex_image_generation_route_provider(state, route_provider)?;
        if provider_is_codex_image_generation_oauth_target(&candidate) {
            return prepare_codex_image_generation_provider(candidate, body).map(Some);
        }
        if request_model.is_some_and(|request_model| request_model.eq_ignore_ascii_case(&model))
            && codex_route_provider_matched_request_model(&candidate)
        {
            // 用户显式把 gpt-image-* 这类图片模型路由到非官方 Images API 时，保留
            // 该选择；只有没有显式图片 route 时才执行 official 原生能力兜底。
            return Ok(None);
        }
    }

    resolve_codex_image_generation_official_route_by_identity(state, provider, body)
}

fn resolve_codex_v2_image_generation_provider(
    state: &ProxyState,
    provider: &crate::provider::Provider,
    body: &Value,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    let Some(plan) = state.provider_router.codex_v2_route_plan(provider)? else {
        return Ok(None);
    };
    if let Some(resolved) = plan.resolve(provider, body, None)? {
        let candidate = resolved.into_effective_provider();
        return provider_is_codex_image_generation_oauth_target(&candidate)
            .then(|| prepare_codex_image_generation_provider(candidate, body))
            .transpose();
    }

    // Keep the catalog's model order when selecting a textual probe. The
    // official auth decision belongs to the route and is shared by all its models.
    let mut checked_routes = std::collections::HashSet::new();
    for model in &plan.index.compiled.model_catalog {
        if !model_looks_like_openai_codex_route(&model.visible_model)
            || !checked_routes.insert(model.route_id.as_str())
        {
            continue;
        }
        let probe_body = json!({"model": model.visible_model});
        if let Some(resolved) = plan.resolve(provider, &probe_body, None)? {
            let candidate = resolved.into_effective_provider();
            if provider_is_codex_image_generation_oauth_target(&candidate) {
                return prepare_codex_image_generation_provider(candidate, body).map(Some);
            }
        }
    }

    // A native image route can be usable even without a matching text model.
    // Resolve its identity from the same plan so route auth and exclusions apply.
    for route in &plan.index.compiled.routes {
        if !route.enabled || checked_routes.contains(route.id.as_str()) {
            continue;
        }
        if let Some(resolved) = plan.resolve(provider, &Value::Null, Some(&route.id))? {
            let mut candidate = resolved.into_effective_provider();
            if provider_is_codex_image_generation_oauth_target(&candidate) {
                candidate.settings_config["codexResolvedRouteMatched"] = Value::Bool(false);
                return prepare_codex_image_generation_provider(candidate, body).map(Some);
            }
        }
    }
    Ok(None)
}

fn resolve_codex_v2_runtime_provider_from_db(
    state: &ProxyState,
    provider: &crate::provider::Provider,
    body: &Value,
    explicit_route_id: Option<&str>,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    state
        .provider_router
        .resolve_codex_v2_route(provider, body, explicit_route_id)
        .map(|resolved| resolved.map(super::providers::ResolvedCodexRoute::into_effective_provider))
}

/// 判断 provider 是否显式包含 Codex router 配置。
///
/// 兼容 `codexRouting` 新 schema 以及旧版 `codexModelRoutes` / `modelRoutes`，
/// 只用于决定图片请求是否需要额外探测官方 route。
fn codex_provider_has_routing_config(provider: &crate::provider::Provider) -> bool {
    provider
        .settings_config
        .get("codexRouting")
        .or_else(|| provider.settings_config.get("codexModelRoutes"))
        .or_else(|| provider.settings_config.get("modelRoutes"))
        .is_some()
}

fn codex_provider_has_v2_routing(provider: &crate::provider::Provider) -> bool {
    provider
        .settings_config
        .pointer("/codexRouting/schemaVersion")
        .and_then(Value::as_u64)
        == Some(2)
}

/// 生成用于探测 official route 的模型列表。
///
/// 图片请求的模型通常是 `gpt-image-*`，旧 MultiRouter 可能只在 official route
/// 里匹配 `gpt-5.5` / `gpt-5.4` 等文本模型；因此先尝试真实请求模型，再从
/// catalog 和一组稳定 OpenAI/Codex 模型名里探测 official route。
fn codex_image_generation_route_probe_models(
    provider: &crate::provider::Provider,
    request_model: Option<&str>,
) -> Vec<String> {
    let catalog = crate::codex_multirouter::catalog::provider_catalog_models(provider)
        .into_iter()
        .flatten()
        .filter_map(codex_catalog_model_id)
        .filter(|model| model_looks_like_openai_codex_route(model));
    let fallback = [
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-5.5",
        "gpt-5.4",
        "gpt-5.4-mini",
        "gpt-5.3-codex-spark",
    ];
    let mut seen = std::collections::HashSet::new();
    request_model
        .into_iter()
        .map(str::to_string)
        .chain(catalog)
        .chain(fallback.into_iter().map(str::to_string))
        .filter(|model| seen.insert(model.to_ascii_lowercase()))
        .collect()
}

/// 粗略识别 OpenAI/Codex 文本 route 名称，避免用 Qwen/DeepSeek route 误探测 official。
fn model_looks_like_openai_codex_route(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.starts_with("gpt-") || lower.starts_with('o')
}

/// 物化图片请求探测命中的 route。
///
/// route 引用真实 target provider 时复用已有 materialize 逻辑，让 official seed、
/// 污染过的本地代理 base_url 和托管 OAuth meta 的判断保持与 Responses 转发一致。
fn materialize_codex_image_generation_route_provider(
    state: &ProxyState,
    route_provider: crate::provider::Provider,
) -> Result<crate::provider::Provider, ProxyError> {
    let Some(target_provider_id) =
        super::providers::codex_route_target_provider_id(&route_provider)
    else {
        return Ok(route_provider);
    };

    match state
        .provider_router
        .get_provider_by_id(target_provider_id, "codex")
    {
        Ok(Some(target_provider)) => Ok(
            super::providers::materialize_codex_routed_provider_from_target(
                &route_provider,
                &target_provider,
            ),
        ),
        Ok(None) => {
            log::warn!(
                "[codex] Image Gen route 引用了不存在的目标 provider {}，跳过本次 official 探测",
                target_provider_id
            );
            Ok(route_provider)
        }
        Err(err) => Err(ProxyError::DatabaseError(err.to_string())),
    }
}

/// 按 route 身份兜底查找 official OAuth 图片通道。
///
/// 旧路由可能只为 official route 写了文本模型匹配，导致 `gpt-image-*` 请求先落到
/// `defaultRouteId`。图片生成属于 Codex/OpenAI 原生能力；当没有显式图片 route 时，
/// 应扫描 MultiRouter 中的 official OAuth route，而不是把图片请求发给 DeepSeek/Qwen。
fn resolve_codex_image_generation_official_route_by_identity(
    state: &ProxyState,
    provider: &crate::provider::Provider,
    body: &Value,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    for route in codex_image_generation_routes(provider) {
        if !codex_image_generation_route_is_enabled(route) {
            continue;
        }

        let mut route_provider =
            super::providers::build_codex_route_probe_provider(provider, route, None);
        if let Some(settings) = route_provider.settings_config.as_object_mut() {
            // 这里是 endpoint 专属兜底，不是请求模型真实命中该 route。把 matched
            // 标成 false，便于日志和后续转换区分“图片原生能力回官方”和普通模型匹配。
            settings.insert("codexResolvedRouteMatched".to_string(), json!(false));
        }
        let candidate = materialize_codex_image_generation_route_provider(state, route_provider)?;
        if provider_is_codex_image_generation_oauth_target(&candidate) {
            return prepare_codex_image_generation_provider(candidate, body).map(Some);
        }
    }

    Ok(None)
}

/// 提取 MultiRouter 里可参与图片生成兜底扫描的 route 列表。
fn codex_image_generation_routes(provider: &crate::provider::Provider) -> Vec<&Value> {
    if let Some(routing) = provider.settings_config.get("codexRouting") {
        if let Some(routes) = routing.as_array() {
            return routes.iter().collect();
        }
        if routing
            .get("enabled")
            .and_then(|value| value.as_bool())
            .is_some_and(|enabled| !enabled)
        {
            return Vec::new();
        }
        return routing
            .get("routes")
            .and_then(|value| value.as_array())
            .map(|routes| routes.iter().collect())
            .unwrap_or_default();
    }

    provider
        .settings_config
        .get("codexModelRoutes")
        .or_else(|| provider.settings_config.get("modelRoutes"))
        .and_then(|value| value.as_array())
        .map(|routes| routes.iter().collect())
        .unwrap_or_default()
}

/// 判断 route 是否启用，缺省按启用处理以兼容旧配置。
fn codex_image_generation_route_is_enabled(route: &Value) -> bool {
    route
        .get("enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// 判断 route provider 是否由请求原模型显式命中，而不是 defaultRouteId 兜底命中。
fn codex_route_provider_matched_request_model(provider: &crate::provider::Provider) -> bool {
    provider
        .settings_config
        .get("codexResolvedRouteMatched")
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// 判断 provider 是否能代表 ChatGPT/Codex 官方 OAuth 图片通道。
fn provider_is_codex_image_generation_oauth_target(provider: &crate::provider::Provider) -> bool {
    // Managed authentication also covers xAI and Copilot; neither is an official
    // OpenAI Images fallback, even when exposed under an OpenAI-looking alias.
    if provider.is_xai_oauth() || provider.is_github_copilot() {
        return false;
    }
    provider.is_codex_oauth()
        || provider.uses_managed_account_auth()
        || is_codex_official_managed_oauth_provider(provider)
        || (super::providers::is_codex_official_provider(provider)
            && super::providers::provider_uses_native_codex_auth(provider))
}

/// 清理图片请求不应继承的文本 route 模型覆盖。
///
/// Images API 的 `model` 是图像模型名，不能被 MultiRouter 文本 route 的
/// `codexResolvedUpstreamModelOverride` 覆盖成 `gpt-5.5`。该清理只作用于本次
/// request-local provider，不写回用户配置。
/// Native capability fallback may use absent image rows, but explicit catalog
/// exclusions and ambiguous identities must stop before upstream dispatch.
fn prepare_codex_image_generation_provider(
    mut provider: crate::provider::Provider,
    body: &Value,
) -> Result<crate::provider::Provider, ProxyError> {
    codex_image_generation_catalog_entry(&provider, body)?;
    if let Some(settings) = provider.settings_config.as_object_mut() {
        settings.remove("codexResolvedUpstreamModelOverride");
    }
    Ok(provider)
}

fn codex_image_generation_catalog_entry<'a>(
    provider: &'a crate::provider::Provider,
    body: &Value,
) -> Result<Option<&'a Value>, ProxyError> {
    use crate::codex_multirouter::catalog::{lookup_provider_catalog_model, CatalogModelLookup};

    if let Some(model) = body.get("model").and_then(Value::as_str) {
        match lookup_provider_catalog_model(provider, model) {
            CatalogModelLookup::Found(entry)
                if entry.get("enabled").and_then(Value::as_bool) == Some(false) =>
            {
                return Err(ProxyError::InvalidRequest(
                    "The requested image model is excluded from this provider's catalog"
                        .to_string(),
                ));
            }
            CatalogModelLookup::Ambiguous => {
                return Err(ProxyError::InvalidRequest(
                    "The requested image model has an ambiguous catalog identity".to_string(),
                ));
            }
            CatalogModelLookup::Found(entry) => return Ok(Some(entry)),
            // Missing image rows may use the native-image capability fallback.
            CatalogModelLookup::Missing => {}
        }
    }
    Ok(None)
}

/// Preserve native image bytes unless the selected catalog explicitly maps the
/// requested image identity. Text defaults and route overrides do not apply.
fn prepare_codex_image_generation_payload(
    provider: &crate::provider::Provider,
    mut body: Value,
    body_bytes: Bytes,
) -> Result<(Value, Bytes), ProxyError> {
    let upstream_model = codex_image_generation_catalog_entry(provider, &body)?.and_then(|entry| {
        entry
            .get("upstreamModel")
            .or_else(|| entry.get("upstream_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty())
    });
    let Some(upstream_model) = upstream_model else {
        return Ok((body, body_bytes));
    };
    if body.get("model").and_then(Value::as_str) == Some(upstream_model) {
        return Ok((body, body_bytes));
    }
    body["model"] = json!(upstream_model);
    let body_bytes = serde_json::to_vec(&body).map(Bytes::from).map_err(|err| {
        ProxyError::Internal(format!("Failed to encode image request body: {err}"))
    })?;
    Ok((body, body_bytes))
}

/// 记录第三方 Agent API 转发到 Codex OAuth 前的 Unicode 摘要，避免把用户 prompt 原文写入日志。
///
/// 该诊断只在 `/v1/chat/completions` 转 Codex Responses 时触发，用于区分“本地出站前已是问号”
/// 和“上游返回后才表现为乱码”。字段只包含长度、非 ASCII 数、问号数和哈希，不包含正文。
fn log_external_codex_unicode_probe(ctx: &RequestContext, outbound_body: &Value) {
    let stats = collect_external_codex_unicode_stats(outbound_body);
    super::codex_router_log::append_event(
        "external_chat_unicode_probe",
        &[
            ("session", ctx.session_id.clone()),
            ("model", ctx.request_model.clone()),
            ("provider", ctx.provider.id.clone()),
            ("text_parts", stats.text_parts.to_string()),
            ("chars", stats.char_count.to_string()),
            ("non_ascii", stats.non_ascii_count.to_string()),
            ("question_marks", stats.question_mark_count.to_string()),
            (
                "replacement_chars",
                stats.replacement_char_count.to_string(),
            ),
            ("text_hash", stats.text_hash),
        ],
    );
}

/// 第三方 Agent API Unicode 诊断统计；只保存不可逆摘要，避免泄漏 prompt 内容。
struct ExternalCodexUnicodeStats {
    text_parts: usize,
    char_count: usize,
    non_ascii_count: usize,
    question_mark_count: usize,
    replacement_char_count: usize,
    text_hash: String,
}

/// 从 Codex Responses 请求体中提取文本统计，用于判断中文是否在本地转换阶段损坏。
fn collect_external_codex_unicode_stats(body: &Value) -> ExternalCodexUnicodeStats {
    let mut texts = Vec::new();
    if let Some(instructions) = body.get("instructions").and_then(Value::as_str) {
        texts.push(instructions);
    }
    collect_external_codex_input_texts(body.get("input"), &mut texts);

    let mut char_count = 0;
    let mut non_ascii_count = 0;
    let mut question_mark_count = 0;
    let mut replacement_char_count = 0;
    for text in &texts {
        for ch in text.chars() {
            char_count += 1;
            if !ch.is_ascii() {
                non_ascii_count += 1;
            }
            if ch == '?' {
                question_mark_count += 1;
            }
            if ch == '\u{FFFD}' {
                replacement_char_count += 1;
            }
        }
    }

    let joined = texts.join("\n");
    ExternalCodexUnicodeStats {
        text_parts: texts.len(),
        char_count,
        non_ascii_count,
        question_mark_count,
        replacement_char_count,
        text_hash: if joined.is_empty() {
            "empty".to_string()
        } else {
            short_sha256_hex(joined.as_bytes())
        },
    }
}

/// 遍历 Codex Responses 的 `input[].content[].text`，只收集用户可见文本字段。
fn collect_external_codex_input_texts<'a>(value: Option<&'a Value>, texts: &mut Vec<&'a str>) {
    let Some(Value::Array(items)) = value else {
        return;
    };
    for item in items {
        let Some(content_parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in content_parts {
            if matches!(
                part.get("type").and_then(Value::as_str),
                Some("input_text" | "output_text")
            ) {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
        }
    }
}

fn resolve_external_openai_compatible_provider(
    state: &ProxyState,
    body: &Value,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    match profile.backend_type {
        ExternalOpenAiApiBackendType::Provider => {
            let provider = resolve_external_provider_target(state, profile)?;
            if provider.as_ref().is_some_and(is_codex_router_provider) {
                resolve_external_codex_router_target(state, body, profile)
            } else {
                Ok(provider)
            }
        }
        ExternalOpenAiApiBackendType::CodexRouterRoute => {
            resolve_external_codex_router_target(state, body, profile)
        }
    }
}

/// 为 raw passthrough 解析第三方 OpenAI-compatible API 后端。
///
/// 普通 provider profile 仍直接固定到该 provider；Codex Router profile 若绑定了
/// route_id，则使用该 route；若只绑定 router，本次请求交给 forwarder 的 raw
/// resolver 统一处理，避免在 handler 层走旧的 defaultRouteId 模型兜底。
fn resolve_external_openai_compatible_provider_for_raw(
    state: &ProxyState,
    body: &Value,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    match profile.backend_type {
        ExternalOpenAiApiBackendType::Provider => resolve_external_provider_target(state, profile),
        ExternalOpenAiApiBackendType::CodexRouterRoute => {
            resolve_external_codex_router_raw_target(state, body, profile)
        }
    }
}

/// 从请求体中提取模型名，仅用于尚未创建 RequestContext 时构造错误响应。
fn request_model_from_body(body: &Value) -> String {
    body.get("model")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// 解析普通 provider target；非 Codex provider 会被临时包装成 OpenAI wire provider。
fn resolve_external_provider_target(
    state: &ProxyState,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    let Some(app_type) = profile.app_type.as_deref() else {
        return Ok(None);
    };
    let Some(provider_id) = profile.provider_id.as_deref() else {
        return Ok(None);
    };
    let providers = state
        .db
        .get_all_providers(app_type)
        .map_err(|e| ProxyError::DatabaseError(e.to_string()))?;
    let Some(provider) = providers.get(provider_id).cloned() else {
        return Ok(None);
    };
    if app_type == AppType::Codex.as_str() {
        if is_codex_official_managed_oauth_provider(&provider) {
            return Ok(Some(build_external_codex_official_oauth_provider(provider)));
        }
        return Ok(Some(provider));
    }
    let app_type = app_type
        .parse::<AppType>()
        .map_err(|e| ProxyError::ConfigError(e.to_string()))?;
    Ok(Some(build_external_openai_provider_from_app_provider(
        provider, &app_type,
    )))
}

/// 判断 Codex 内置官方源是否表示“使用 CC Switch 托管的 Codex OAuth 登录态”。
fn is_codex_official_managed_oauth_provider(provider: &crate::provider::Provider) -> bool {
    provider.id == "codex-official"
}

/// 解析 Codex router route target。
fn resolve_external_codex_router_target(
    state: &ProxyState,
    body: &Value,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    let providers = state
        .db
        .get_all_providers("codex")
        .map_err(|e| ProxyError::DatabaseError(e.to_string()))?;
    for provider in providers.values() {
        if !is_codex_router_provider(provider) {
            continue;
        }
        if profile
            .provider_id
            .as_deref()
            .is_some_and(|id| id != provider.id)
        {
            continue;
        }
        if !codex_router_contains_route(provider, profile.route_id.as_deref()) {
            continue;
        }
        if let Some(resolved) = resolve_codex_v2_runtime_provider_from_db(
            state,
            provider,
            body,
            profile.route_id.as_deref(),
        )? {
            if profile.route_id.is_some()
                && resolved
                    .settings_config
                    .get("codexResolvedRouteId")
                    .and_then(Value::as_str)
                    != profile.route_id.as_deref()
            {
                continue;
            }
            return Ok(Some(resolved));
        }
        if codex_provider_has_v2_routing(provider) {
            continue;
        }
        if let Some(resolved) =
            super::providers::resolve_codex_model_routed_provider(provider, body)
        {
            if profile.route_id.is_some()
                && resolved
                    .settings_config
                    .get("codexResolvedRouteId")
                    .or_else(|| resolved.settings_config.get("routeId"))
                    .and_then(|value| value.as_str())
                    != profile.route_id.as_deref()
            {
                continue;
            }
            if let Some(target_provider_id) =
                super::providers::codex_route_target_provider_id(&resolved)
            {
                let target = state
                    .db
                    .get_provider_by_id(target_provider_id, "codex")
                    .map_err(|e| ProxyError::DatabaseError(e.to_string()))?
                    .ok_or_else(|| {
                        ProxyError::InvalidRequest(format!(
                            "Codex router route target provider not found: {target_provider_id}"
                        ))
                    })?;
                return Ok(Some(
                    super::providers::materialize_codex_routed_provider_from_target(
                        &resolved, &target,
                    ),
                ));
            }
            return Ok(Some(resolved));
        }
    }
    Ok(None)
}

/// 为 raw passthrough 解析外部 API 绑定的 Codex router。
///
/// 这里不强制要求请求体有 `model`。没有具体 route_id 时返回 router provider 本身，
/// 让 forwarder 的 raw resolver 负责“显式模型命中 -> official -> default”的统一策略。
fn resolve_external_codex_router_raw_target(
    state: &ProxyState,
    body: &Value,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    let providers = state
        .db
        .get_all_providers("codex")
        .map_err(|e| ProxyError::DatabaseError(e.to_string()))?;
    for provider in providers.values() {
        if !is_codex_router_provider(provider) {
            continue;
        }
        if profile
            .provider_id
            .as_deref()
            .is_some_and(|id| id != provider.id)
        {
            continue;
        }
        if !codex_router_contains_route(provider, profile.route_id.as_deref()) {
            continue;
        }

        let Some(route_id) = profile.route_id.as_deref() else {
            return Ok(Some(provider.clone()));
        };
        if let Some(resolved) =
            resolve_codex_v2_runtime_provider_from_db(state, provider, body, Some(route_id))?
        {
            return Ok(Some(resolved));
        }
        if codex_provider_has_v2_routing(provider) {
            continue;
        }
        let Some(route) = codex_router_route_by_id(provider, route_id) else {
            continue;
        };
        let route_provider =
            super::providers::build_codex_route_probe_provider(provider, route, None);
        if let Some(target_provider_id) =
            super::providers::codex_route_target_provider_id(&route_provider)
        {
            let target = state
                .db
                .get_provider_by_id(target_provider_id, "codex")
                .map_err(|e| ProxyError::DatabaseError(e.to_string()))?
                .ok_or_else(|| {
                    ProxyError::InvalidRequest(format!(
                        "Codex router route target provider not found: {target_provider_id}"
                    ))
                })?;
            return Ok(Some(
                super::providers::materialize_codex_routed_provider_from_target(
                    &route_provider,
                    &target,
                ),
            ));
        }
        return Ok(Some(route_provider));
    }
    Ok(None)
}

/// 判断 provider 是否是显式开启的 Codex router。
fn is_codex_router_provider(provider: &crate::provider::Provider) -> bool {
    provider
        .settings_config
        .get("codexRouting")
        .and_then(|routing| routing.get("enabled"))
        .and_then(|enabled| enabled.as_bool())
        .unwrap_or(false)
}

/// 按 id 查找 Codex router route。
fn codex_router_route_by_id<'a>(
    provider: &'a crate::provider::Provider,
    route_id: &str,
) -> Option<&'a Value> {
    provider
        .settings_config
        .pointer("/codexRouting/routes")
        .and_then(Value::as_array)
        .and_then(|routes| {
            routes.iter().find(|route| {
                route.get("enabled").and_then(Value::as_bool) != Some(false)
                    && route.get("id").and_then(Value::as_str) == Some(route_id)
            })
        })
}

/// 判断 Codex router 是否包含指定 route。
fn codex_router_contains_route(
    provider: &crate::provider::Provider,
    route_id: Option<&str>,
) -> bool {
    let Some(route_id) = route_id else {
        return true;
    };
    provider
        .settings_config
        .pointer("/codexRouting/routes")
        .and_then(|routes| routes.as_array())
        .map(|routes| {
            routes.iter().any(|route| {
                route.get("enabled").and_then(|value| value.as_bool()) != Some(false)
                    && route.get("id").and_then(|value| value.as_str()) == Some(route_id)
            })
        })
        .unwrap_or(false)
}

/// 生成第三方 Agent API 可见的模型列表。
fn external_openai_api_models_response(
    state: &ProxyState,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Value, ProxyError> {
    let models = match profile.backend_type {
        ExternalOpenAiApiBackendType::Provider => {
            let provider = resolve_external_provider_source(state, profile)?.ok_or_else(|| {
                ProxyError::InvalidRequest("External API provider target not found".to_string())
            })?;
            if profile.app_type.as_deref() == Some("codex")
                && codex_provider_has_v2_routing(&provider)
            {
                external_codex_router_model_entries(state, &provider, profile)?
            } else {
                external_provider_model_entries(&provider, profile)
            }
        }
        ExternalOpenAiApiBackendType::CodexRouterRoute => {
            let provider = profile
                .provider_id
                .as_deref()
                .map(|id| state.db.get_provider_by_id(id, AppType::Codex.as_str()))
                .transpose()
                .map_err(|error| ProxyError::DatabaseError(error.to_string()))?
                .flatten();
            match provider {
                Some(provider) => external_codex_router_model_entries(state, &provider, profile)?,
                None => Vec::new(),
            }
        }
    };
    Ok(json!({
        "object": "list",
        "data": models,
        "models": models
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .map(|id| json!({ "id": id }))
            .collect::<Vec<_>>()
    }))
}

/// 解析原始 provider target；用于展示模型列表，避免 synthetic provider 丢失模型 catalog。
fn resolve_external_provider_source(
    state: &ProxyState,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Option<crate::provider::Provider>, ProxyError> {
    let Some(app_type) = profile.app_type.as_deref() else {
        return Ok(None);
    };
    let Some(provider_id) = profile.provider_id.as_deref() else {
        return Ok(None);
    };
    state
        .db
        .get_provider_by_id(provider_id, app_type)
        .map_err(|error| ProxyError::DatabaseError(error.to_string()))
}

/// 从普通 provider 配置中提取可展示模型。
fn external_provider_model_entries(
    provider: &crate::provider::Provider,
    profile: &ExternalOpenAiApiProfile,
) -> Vec<Value> {
    let mut ids = Vec::new();
    let mut entries = Vec::new();
    let catalog_models = crate::codex_multirouter::catalog::read_provider_catalog(provider)
        .and_then(|catalog| catalog.get("models"));
    let project = provider_model_projection(provider);
    // 官方 OAuth provider 的目录由前端通过专用 Codex 模型接口持久化；这里只读取
    // provider/profile 的真实数据，避免无条件混入与账号权限无关的旧静态模型。
    if catalog_models.is_some() {
        collect_string_array(&mut ids, catalog_models);
        collect_model_objects(&mut entries, catalog_models, &project);
    } else {
        collect_string_array(&mut ids, provider.settings_config.get("models"));
        collect_string_array(&mut ids, provider.settings_config.get("modelList"));
        collect_model_objects(
            &mut entries,
            provider.settings_config.get("models"),
            &project,
        );
        collect_model_objects(
            &mut entries,
            provider.settings_config.get("modelList"),
            &project,
        );
        if let Some(model) = provider
            .settings_config
            .get("model")
            .or_else(|| provider.settings_config.get("defaultModel"))
            .and_then(|value| value.as_str())
        {
            ids.push(model.to_string());
        }
        if let Some(model) = profile.default_model.as_deref() {
            ids.push(model.to_string());
        }
    }
    ids.sort();
    ids.dedup();
    entries.extend(
        ids.into_iter()
            .filter(|id| !id.trim().is_empty())
            .filter_map(|id| project(&id, &Value::Null)),
    );
    dedup_openai_model_entries(entries)
}

/// 从 Codex router route 中提取可展示模型。
fn external_codex_router_model_entries(
    state: &ProxyState,
    provider: &crate::provider::Provider,
    profile: &ExternalOpenAiApiProfile,
) -> Result<Vec<Value>, ProxyError> {
    if codex_provider_has_v2_routing(provider) {
        let Some(plan) = state.provider_router.codex_v2_route_plan(provider)? else {
            return Ok(Vec::new());
        };
        let entries = plan
            .index
            .compiled
            .model_catalog
            .iter()
            .filter(|model| {
                profile
                    .route_id
                    .as_deref()
                    .is_none_or(|route_id| model.route_id == route_id)
            })
            .map(|model| {
                let mut source = serde_json::Map::new();
                source.insert("displayName".to_string(), json!(model.display_name));
                if let Some(context_window) = model.capability_summary.context_window {
                    source.insert("contextWindow".to_string(), json!(context_window));
                }
                if !model.capability_summary.input_modalities.is_empty() {
                    source.insert(
                        "inputModalities".to_string(),
                        json!(model.capability_summary.input_modalities),
                    );
                }
                if let Some(reasoning) = &model.capability_summary.reasoning {
                    source.insert("reasoning".to_string(), reasoning.clone());
                }
                if let Some(supported) = model.capability_summary.supports_parallel_tool_calls {
                    source.insert("supportsParallelToolCalls".to_string(), json!(supported));
                }
                openai_model_entry_with_source(
                    &model.visible_model,
                    "cc-switch",
                    &Value::Object(source),
                )
            })
            .collect::<Vec<_>>();
        return Ok(dedup_openai_model_entries(entries));
    }
    let mut ids = Vec::new();
    let mut entries = Vec::new();
    let catalog_models = crate::codex_multirouter::catalog::read_provider_catalog(provider)
        .and_then(|catalog| catalog.get("models"));
    let catalog_sources = collect_model_sources_by_id(catalog_models);
    let project = provider_model_projection(provider);
    if let Some(routes) = provider
        .settings_config
        .pointer("/codexRouting/routes")
        .and_then(|routes| routes.as_array())
    {
        for route in routes {
            if route.get("enabled").and_then(|value| value.as_bool()) == Some(false) {
                continue;
            }
            if profile.route_id.is_some()
                && route.get("id").and_then(|value| value.as_str()) != profile.route_id.as_deref()
            {
                continue;
            }
            let route_ids_start = ids.len();
            collect_string_array(&mut ids, route.pointer("/match/models"));
            collect_string_array(&mut ids, route.get("models"));
            collect_string_array(&mut ids, route.pointer("/modelSelection/models"));
            collect_model_objects(&mut entries, route.pointer("/match/models"), &project);
            collect_model_objects(&mut entries, route.get("models"), &project);
            collect_model_objects(
                &mut entries,
                route.pointer("/modelSelection/models"),
                &project,
            );
            if ids.len() == route_ids_start {
                collect_string_array(&mut ids, route.pointer("/match/prefixes"));
                collect_string_array(&mut ids, route.get("matchPrefixes"));
                collect_string_array(&mut ids, route.get("match_prefixes"));
            }
        }
    }
    if let Some(model) = profile.default_model.as_deref() {
        ids.push(model.to_string());
    }
    ids.sort();
    ids.dedup();
    entries.extend(
        ids.into_iter()
            .filter(|id| !id.trim().is_empty())
            .filter_map(|id| {
                let source = catalog_sources
                    .get(id.as_str())
                    .copied()
                    .unwrap_or(&Value::Null);
                project(&id, source)
            }),
    );
    Ok(dedup_openai_model_entries(entries))
}

/// 收集字符串数组里的模型 id。
fn collect_string_array(ids: &mut Vec<String>, value: Option<&Value>) {
    if let Some(values) = value.and_then(|value| value.as_array()) {
        for value in values {
            if let Some(id) = value.as_str() {
                ids.push(id.to_string());
            }
        }
    }
}

/// 收集对象数组里的模型 id。
fn collect_model_objects(
    entries: &mut Vec<Value>,
    value: Option<&Value>,
    project: impl Fn(&str, &Value) -> Option<Value>,
) {
    if let Some(values) = value.and_then(|value| value.as_array()) {
        for value in values {
            if value.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(id) = codex_catalog_model_id(value).or_else(|| {
                value
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }) {
                entries.extend(project(&id, value));
            }
        }
    }
}

/// 按模型 id 建立 catalog 对象索引，供 route 只有字符串 match 时回填上下文窗口。
fn collect_model_sources_by_id(value: Option<&Value>) -> std::collections::HashMap<String, &Value> {
    let mut sources = std::collections::HashMap::new();
    if let Some(values) = value.and_then(|value| value.as_array()) {
        for value in values {
            let Some(id) = codex_catalog_model_id(value) else {
                continue;
            };
            sources.entry(id).or_insert(value);
        }
    }
    sources
}

/// 构造 OpenAI-compatible model entry。
fn openai_model_entry(id: &str, owner: &str) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": 0,
        "owned_by": owner
    })
}

/// Admit and resolve model entries through the same catalog index for the entire listing.
fn provider_model_projection(
    provider: &crate::provider::Provider,
) -> impl Fn(&str, &Value) -> Option<Value> + '_ {
    use crate::codex_multirouter::catalog::{
        provider_catalog_models, CatalogModelIndex, CatalogModelLookup,
    };
    use crate::reasoning_capabilities::{
        catalog::global_library, provider_metadata::detect_platform,
        resolve_codex_model_capability_for_indexed_provider,
        resolve_codex_model_capability_for_model_source,
    };

    let index =
        provider_catalog_models(provider).map(|_| CatalogModelIndex::for_provider(provider));
    let platform = detect_platform(provider);
    let library = std::cell::OnceCell::new();
    let official_models = std::cell::OnceCell::new();
    move |id, source| {
        let resolved = if let Some(index) = &index {
            match index.lookup(id) {
                CatalogModelLookup::Found(row)
                    if row.get("enabled").and_then(Value::as_bool) != Some(false) => {}
                _ => return None,
            }
            resolve_codex_model_capability_for_indexed_provider(
                provider,
                index,
                platform,
                id,
                library.get_or_init(global_library).as_deref(),
                official_models.get_or_init(|| {
                    crate::codex_config::codex_official_models_snapshot().unwrap_or_default()
                }),
            )
        } else {
            resolve_codex_model_capability_for_model_source(provider, id, source)
        };
        Some(openai_model_entry_with_reasoning_source(
            id,
            "cc-switch",
            source,
            resolved.capability,
        ))
    }
}

/// Serialize an already-compiled catalog projection without reinterpreting its
/// provider identity; raw provider sources use the contextual resolver above.
fn openai_model_entry_with_source(id: &str, owner: &str, source: &Value) -> Value {
    let capability =
        crate::proxy::providers::codex_reasoning::reasoning_capability_from_model_entry(source);
    openai_model_entry_with_reasoning_source(id, owner, source, capability)
}

fn openai_model_entry_with_reasoning_source(
    id: &str,
    owner: &str,
    source: &Value,
    capability: Option<crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability>,
) -> Value {
    let mut entry = openai_model_entry(id, owner);
    if let Some(display_name) = extract_model_display_name(source) {
        if let Some(object) = entry.as_object_mut() {
            object.insert("display_name".to_string(), json!(display_name));
            object.insert("displayName".to_string(), json!(display_name));
            object.insert("name".to_string(), json!(display_name));
        }
    }
    if let Some(context_window) = extract_model_context_window(source) {
        if let Some(object) = entry.as_object_mut() {
            // Codex Desktop 不同版本在 `/v1/models` 的 data[] 分支上读取的字段名不完全一致；
            // 同时投 snake_case 与 camelCase，避免 renderer 忽略上下文后回退到默认 128k。
            object.insert("context_window".to_string(), json!(context_window));
            object.insert("max_context_window".to_string(), json!(context_window));
            object.insert("contextWindow".to_string(), json!(context_window));
            object.insert("maxContextWindow".to_string(), json!(context_window));
        }
    }
    if let Some(source_object) = source.as_object() {
        if let Some(modalities) =
            crate::services::model_fetch::extract_input_modalities(source_object)
        {
            entry["input_modalities"] = json!(modalities);
            entry["inputModalities"] = json!(modalities);
        }
        if let Some(supports_image) =
            crate::services::model_fetch::extract_supports_image(source_object)
        {
            entry["supports_image"] = json!(supports_image);
            entry["supportsImage"] = json!(supports_image);
        }
        if let Some(supported) =
            crate::services::model_fetch::extract_model_identity_fields(source_object)
                .supports_parallel_tool_calls
        {
            entry["supports_parallel_tool_calls"] = json!(supported);
            entry["supportsParallelToolCalls"] = json!(supported);
        }
    }
    if let Some(capability) = capability {
        // Publish runtime fields only, never provider provenance or diagnostics.
        let mut reasoning = json!({
            "schemaVersion": 2,
            "supportStatus": capability.effective_support_status(),
            "controlKind": capability.effective_control_kind(),
            "supportedEfforts": capability.supported_efforts,
            "defaultEffort": capability.default_effort,
            "disableAllowed": capability.disable_allowed,
            "upstream": capability.upstream,
        });
        if let Some(ultra) = capability.codex_ultra_orchestration {
            reasoning["codexUltraOrchestration"] = json!(ultra);
        }
        if let Some(format) = capability.output_format.filter(|format| {
            format == "reasoning_content"
                || crate::proxy::providers::codex_reasoning::validate_upstream_wire_contract(
                    format,
                    "reasoning_effort",
                )
                .is_ok()
        }) {
            reasoning["outputFormat"] = json!(format);
        }
        entry["reasoning"] = reasoning;
    }
    entry
}

/// 从 model catalog 条目读取用户声明的显示名，兼容已有字段命名。
fn extract_model_display_name(value: &Value) -> Option<String> {
    const KEYS: &[&str] = &["display_name", "displayName", "name", "title"];
    KEYS.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|name| {
            name.as_str()
                .map(str::trim)
                .filter(|display| !display.is_empty())
                .map(str::to_string)
        })
}

/// 从 model catalog 条目中读取正整数上下文窗口，兼容 snake_case 与 camelCase。
fn extract_model_context_window(value: &Value) -> Option<u64> {
    const KEYS: &[&str] = &[
        "context_window",
        "max_context_window",
        "contextWindow",
        "maxContextWindow",
    ];

    KEYS.iter()
        .filter_map(|key| value.get(*key))
        .find_map(parse_positive_model_u64)
}

/// 只接受 JSON 数字或纯数字字符串，避免把单位文本误导出给第三方 API。
fn parse_positive_model_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().filter(|number| *number > 0),
        Value::String(text) => text.trim().parse::<u64>().ok().filter(|number| *number > 0),
        _ => None,
    }
}

/// 按模型 id 去重；对象来源先进入列表，因此能优先保留 context 字段。
fn dedup_openai_model_entries(entries: Vec<Value>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut deduped = entries
        .into_iter()
        .filter(|entry| {
            let Some(id) = entry.get("id").and_then(|value| value.as_str()) else {
                return false;
            };
            seen.insert(id.to_string())
        })
        .collect::<Vec<_>>();
    deduped.sort_by(|a, b| {
        let a_id = a.get("id").and_then(|value| value.as_str()).unwrap_or("");
        let b_id = b.get("id").and_then(|value| value.as_str()).unwrap_or("");
        a_id.cmp(b_id)
    });
    deduped
}

/// 从其他 app provider 构造本次请求专用的 OpenAI wire provider。
fn build_external_openai_provider_from_app_provider(
    provider: crate::provider::Provider,
    app_type: &AppType,
) -> crate::provider::Provider {
    let (base_url, api_key) = provider.resolve_usage_credentials(app_type);
    let model = provider
        .settings_config
        .get("model")
        .or_else(|| provider.settings_config.get("defaultModel"))
        .and_then(|value| value.as_str())
        .unwrap_or("default");
    let mut synthetic = provider.clone();
    synthetic.id = format!(
        "external-openai-api::{}::{}",
        app_type.as_str(),
        provider.id
    );
    synthetic.name = format!("{} via OpenAI API", provider.name);
    synthetic.settings_config = json!({
        "base_url": base_url,
        "auth": { "OPENAI_API_KEY": api_key },
        "model": model,
        "apiFormat": "openai_chat"
    });
    synthetic
}

/// 为第三方 Agent API 构造只在本次请求内使用的 Codex 官方 OAuth provider。
///
/// 内置 `codex-official` 在数据库里故意保存为空 config/auth，用于表达“恢复官方登录态”。
/// 代理请求需要显式标记 `codex_oauth`，这样下游适配器会注入托管 OAuth 并转到 ChatGPT Codex 后端。
fn build_external_codex_official_oauth_provider(
    provider: crate::provider::Provider,
) -> crate::provider::Provider {
    let mut synthetic = provider.clone();
    let mut meta = synthetic.meta.unwrap_or_default();
    meta.provider_type = Some("codex_oauth".to_string());
    synthetic.meta = Some(meta);
    // 保留动态刷新的 modelCatalog、默认模型和其它 provider 设置。Codex adapter 会根据
    // provider_type 注入官方端点与托管 token，无需再用旧静态配置覆盖整份 settings。
    synthetic
}

/// 生成 External OpenAI-compatible API 的鉴权错误响应。
fn external_openai_api_auth_error_response(
    err: ExternalOpenAiApiAuthError,
) -> axum::response::Response {
    let (status, message, code) = match err {
        ExternalOpenAiApiAuthError::Disabled => (
            StatusCode::FORBIDDEN,
            "External OpenAI-compatible API is disabled in CC Switch.",
            "external_openai_api_disabled",
        ),
        ExternalOpenAiApiAuthError::MissingKey => (
            StatusCode::UNAUTHORIZED,
            "Missing External OpenAI-compatible API key.",
            "external_openai_api_key_missing",
        ),
        ExternalOpenAiApiAuthError::InvalidKey => (
            StatusCode::UNAUTHORIZED,
            "Invalid External OpenAI-compatible API key.",
            "external_openai_api_key_invalid",
        ),
    };
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": "authentication_error",
                "code": code,
                "param": Value::Null
            }
        })),
    )
        .into_response()
}

/// 生成 External OpenAI-compatible API 的路由错误响应。
fn external_openai_api_route_error_response(model: &str) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "message": format!(
                    "External OpenAI-compatible API has no enabled backend route for model `{model}`."
                ),
                "type": "invalid_request_error",
                "code": "external_openai_api_route_not_found",
                "param": "model"
            }
        })),
    )
        .into_response()
}

/// 生成 External OpenAI-compatible API 的暂不支持能力错误响应。
#[cfg(test)]
fn external_openai_api_unsupported_response(
    message: impl Into<String>,
    param: &str,
) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "message": message.into(),
                "type": "invalid_request_error",
                "code": "external_openai_api_unsupported_backend",
                "param": param
            }
        })),
    )
        .into_response()
}

async fn handle_codex_responses_to_chat_transform(
    upstream: CodexTransformUpstream,
    ctx: &RequestContext,
    state: &ProxyState,
    is_stream: bool,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    let status = response.status();
    if !status.is_success() {
        return handle_codex_responses_error_response(response, ctx, status).await;
    }
    if is_stream {
        let stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            Some(StreamLogContext {
                request_trace: ctx.request_health_trace.clone(),
                session_id: ctx.session_id.clone(),
                model: ctx
                    .outbound_model
                    .clone()
                    .unwrap_or_else(|| ctx.request_model.clone()),
                provider_id: ctx.provider.id.clone(),
            }),
            ctx.app_config.capacity_retry_enabled,
        );
        let sse_stream = openai_compat::create_chat_sse_stream_from_codex_responses(
            stream,
            ctx.request_model.clone(),
        );
        let logged_stream = create_logged_passthrough_stream(
            sse_stream,
            ctx.tag,
            None,
            ctx.streaming_timeout_config(),
            connection_guard,
        );
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "Cache-Control",
            axum::http::HeaderValue::from_static("no-cache"),
        );
        let body = axum::body::Body::from_stream(logged_stream);
        return Ok((headers, body).into_response());
    }

    let _connection_guard = connection_guard;
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let responses_response = if body_str.contains("event:") || body_str.contains("data:") {
        responses_sse_to_response_value(&body_str)?
    } else {
        serde_json::from_slice::<Value>(&body_bytes).map_err(|e| {
            ProxyError::TransformError(format!("Failed to parse upstream responses body: {e}"))
        })?
    };
    let chat_response =
        openai_compat::codex_responses_to_chat_completion(responses_response, &ctx.request_model)?;

    if let Some(usage) = TokenUsage::from_openai_response(&chat_response) {
        let model = chat_response
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or(&ctx.request_model);
        let request_model = ctx.request_model.clone();
        let outbound_model = ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone());
        tokio::spawn({
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let model = model.to_string();
            let session_id = ctx.session_id.clone();
            let latency_ms = ctx.latency_ms();
            async move {
                log_usage(
                    &state,
                    &provider_id,
                    "codex",
                    &model,
                    &request_model,
                    &outbound_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                    Some(session_id),
                )
                .await;
            }
        });
    }

    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    response_headers.remove(axum::http::header::CONTENT_TYPE);
    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let response_body = serde_json::to_vec(&chat_response).map_err(|e| {
        ProxyError::TransformError(format!("Failed to serialize chat response: {e}"))
    })?;
    builder
        .body(axum::body::Body::from(response_body))
        .map_err(|e| ProxyError::Internal(format!("Failed to build response: {e}")))
}

async fn handle_codex_responses_error_response(
    response: super::hyper_client::ProxyResponse,
    ctx: &RequestContext,
    status: axum::http::StatusCode,
) -> Result<axum::response::Response, ProxyError> {
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, _status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    let parsed_value: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| {
        let text = String::from_utf8_lossy(&body_bytes);
        if let Some(message) = upstream_html_error_message(status.as_u16(), Some(&text)) {
            json!({"error": {"message": message, "type": "upstream_error"}})
        } else {
            json!(text.into_owned())
        }
    });
    let chat_error = openai_compat::responses_error_to_chat_error(Some(&parsed_value));
    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    response_headers.remove(axum::http::header::CONTENT_TYPE);
    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    let body = serde_json::to_vec(&chat_error).map_err(|e| {
        ProxyError::TransformError(format!("Failed to serialize chat error response: {e}"))
    })?;
    builder
        .body(axum::body::Body::from(body))
        .map_err(|e| ProxyError::Internal(format!("Failed to build chat error response: {e}")))
}

fn build_chat_proxy_error_response(
    ctx: &RequestContext,
    endpoint: &str,
    error: &ProxyError,
) -> Result<axum::response::Response, ProxyError> {
    let status = axum::http::StatusCode::from_u16(map_proxy_error_to_status(error))
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = json!({
        "error": {
            "message": format!(
                "{} (provider={}, model={}, endpoint={})",
                get_error_message(error),
                ctx.provider.name,
                ctx.request_model,
                endpoint
            ),
            "type": "proxy_error",
            "code": codex_proxy_error_code(error),
            "param": Value::Null
        }
    });
    if let Some(error_object) = body.get_mut("error").and_then(Value::as_object_mut) {
        error.apply_local_transport_error_metadata(error_object);
    }
    let body = serde_json::to_vec(&body)
        .map_err(|e| ProxyError::Internal(format!("Failed to serialize proxy error: {e}")))?;
    let mut builder = axum::response::Response::builder().status(status).header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    if let Some(retry_after_secs) = error.retry_after_secs() {
        if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string()) {
            builder = builder.header(axum::http::header::RETRY_AFTER, value);
        }
    }
    builder
        .body(axum::body::Body::from(body))
        .map_err(|e| ProxyError::Internal(format!("Failed to build proxy error response: {e}")))
}

/// 处理 /v1/responses 请求（OpenAI Responses API - Codex CLI 透传）
pub async fn handle_responses(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_responses_for_app(state, request, AppType::Codex, "Codex", "codex").await
}

fn observe_desktop_admission_failure(
    app_type: &AppType,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    observed_at_ms: i64,
) {
    // This function is used by the Responses POST handler, but keep the route
    // and method guard local so future callers cannot accidentally turn a
    // websocket probe, compact endpoint, or another protocol into a ticket.
    if *app_type != AppType::Codex
        || *method != Method::POST
        || !matches!(
            uri.path(),
            "/responses" | "/v1/responses" | "/v1/v1/responses" | "/codex/v1/responses"
        )
    {
        return;
    }
    let Some((thread_id, Some(turn_id))) = desktop_recovery_identity(headers, &Value::Null) else {
        return;
    };
    super::codex_turn_recovery::observe_final_request_admission_failure(
        &thread_id,
        &turn_id,
        observed_at_ms,
    );
}

/// Prefer the declared SSE media type. For successful streaming requests that
/// do not declare SSE, inspect only a bounded prefix and replay the original
/// chunks. A JSON media type can itself be wrong, so require a recognizable
/// SSE field before replacing it rather than guessing from `stream: true`.
async fn prepare_native_codex_responses_stream(
    response: ProxyResponse,
    request_is_streaming: bool,
    timeouts: StreamingTimeoutConfig,
) -> (ProxyResponse, bool) {
    use std::time::Duration;

    let status = response.status();
    if !status.is_success() || matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
    {
        return (response, false);
    }
    if response.is_sse() {
        return (response, true);
    }
    if !request_is_streaming {
        return (response, false);
    }

    let (mut response, framing) = sniff_response_sse_prefix(
        response,
        Duration::from_secs(timeouts.first_byte_timeout),
        Duration::from_secs(timeouts.idle_timeout),
    )
    .await;
    if framing == SsePrefixMatch::EventStream {
        response.set_sniffed_content_type("text/event-stream");
    } else if framing == SsePrefixMatch::Json && !response.is_json() {
        response.set_sniffed_content_type("application/json");
    }
    (response, framing == SsePrefixMatch::EventStream)
}

fn rebuilt_codex_responses_stream(
    status: StatusCode,
    mut headers: HeaderMap,
    stream: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
) -> super::hyper_client::ProxyResponse {
    // Replay, history projection, and heartbeats can change the byte count.
    headers.remove(axum::http::header::CONTENT_LENGTH);
    super::hyper_client::ProxyResponse::streamed(status, headers, stream)
}

async fn process_rebuilt_native_codex_responses_stream(
    status: StatusCode,
    headers: HeaderMap,
    stream: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    ctx: &RequestContext,
    state: &ProxyState,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Result<axum::response::Response, ProxyError> {
    let response = process_response_with_stream_hint(
        rebuilt_codex_responses_stream(status, headers, stream),
        ctx,
        state,
        &CODEX_PARSER_CONFIG,
        connection_guard,
        true,
    )
    .await?;
    Ok(RebuiltNativeCodexResponsesSse::mark(response))
}

async fn handle_native_codex_responses(
    upstream: CodexTransformUpstream,
    ctx: &RequestContext,
    state: &ProxyState,
    request_is_streaming: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    desktop_reasoning_mapping: bool,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    let (response, is_sse) = prepare_native_codex_responses_stream(
        response,
        request_is_streaming,
        ctx.streaming_timeout_config(),
    )
    .await;
    if is_sse && (request_is_streaming || desktop_reasoning_mapping) {
        let status = response.status();
        let response_headers = response.headers().clone();
        let stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            Some(StreamLogContext {
                request_trace: ctx.request_health_trace.clone(),
                session_id: ctx.session_id.clone(),
                model: ctx
                    .outbound_model
                    .clone()
                    .unwrap_or_else(|| ctx.request_model.clone()),
                provider_id: ctx.provider.id.clone(),
            }),
            ctx.app_config.capacity_retry_enabled,
        );
        let stream: ByteStream = if desktop_reasoning_mapping {
            Box::pin(create_desktop_reasoning_mapping_stream(stream))
        } else {
            Box::pin(stream)
        };
        return process_rebuilt_native_codex_responses_stream(
            status,
            response_headers,
            stream,
            ctx,
            state,
            connection_guard,
        )
        .await;
    }

    let response =
        if desktop_reasoning_mapping && response.status().is_success() && response.is_json() {
            let (mut response_headers, status, body_bytes) =
                read_decoded_body(response, ctx.tag, std::time::Duration::ZERO).await?;
            if let Ok(mut value) = serde_json::from_slice::<Value>(&body_bytes) {
                map_completed_response_for_desktop(&mut value);
                let rebuilt = serde_json::to_vec(&value).map_err(|error| {
                    ProxyError::TransformError(format!(
                        "Failed to serialize mapped Responses response: {error}"
                    ))
                })?;
                strip_entity_headers_for_rebuilt_body(&mut response_headers);
                super::hyper_client::ProxyResponse::buffered(
                    status,
                    response_headers,
                    Bytes::from(rebuilt),
                )
            } else {
                super::hyper_client::ProxyResponse::buffered(status, response_headers, body_bytes)
            }
        } else {
            response
        };

    process_response(response, ctx, state, &CODEX_PARSER_CONFIG, connection_guard).await
}

fn codex_messages_history_request(
    provider: &crate::provider::Provider,
    endpoint: &str,
    mut original_request: Value,
) -> Option<Value> {
    if !super::providers::should_convert_codex_responses_to_messages(provider, endpoint) {
        return None;
    }
    // Only the winning Messages route needs the client's input. Keep its
    // existing allocation and discard the rest of the original request.
    if let Some(fields) = original_request.as_object_mut() {
        fields.retain(|key, _| key == "input");
    }
    Some(original_request)
}

async fn handle_codex_messages_responses(
    upstream: CodexTransformUpstream,
    ctx: &RequestContext,
    state: &ProxyState,
    request_is_streaming: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    request: Value,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    if !response.status().is_success() {
        // The retry stream assumes a successful SSE handshake. Running an
        // HTTP error through it can append a synthetic terminal to a JSON body.
        return process_response(response, ctx, state, &CODEX_PARSER_CONFIG, connection_guard)
            .await;
    }
    let (response, is_sse) = prepare_native_codex_responses_stream(
        response,
        request_is_streaming,
        ctx.streaming_timeout_config(),
    )
    .await;
    if !is_sse {
        return handle_non_streaming_with_history(
            response,
            ctx,
            state,
            &CODEX_PARSER_CONFIG,
            connection_guard,
            Some((state.codex_chat_history.as_ref(), &request)),
        )
        .await;
    }

    let status = response.status();
    let headers = response.headers().clone();
    let usage = create_usage_collector(ctx, state, status.as_u16(), &CODEX_PARSER_CONFIG);
    let frames = create_resilient_responses_sse_frames(
        Box::pin(response.bytes_stream()),
        stream_reconnect,
        Some(StreamLogContext {
            request_trace: ctx.request_health_trace.clone(),
            session_id: ctx.session_id.clone(),
            model: ctx
                .outbound_model
                .clone()
                .unwrap_or_else(|| ctx.request_model.clone()),
            provider_id: ctx.provider.id.clone(),
        }),
        ctx.app_config.capacity_retry_enabled,
        usage.is_some(),
    );
    let history = state.codex_chat_history.clone();
    let stream = observe_codex_messages_responses(frames, history, request, usage.clone());
    let stream = create_logged_preparsed_sse_stream(
        stream,
        ctx.tag,
        usage,
        ctx.streaming_timeout_config(),
        connection_guard,
    );
    // Keep the rebuilt stream out of the generic body buffer and hand its
    // framing proof to the final recovery observer.
    Ok(RebuiltNativeCodexResponsesSse::mark(
        build_streaming_response(status, headers, ctx.tag, stream),
    ))
}

fn observe_codex_messages_responses(
    frames: impl futures::Stream<Item = Result<NativeResponsesFrame, std::io::Error>> + Send + 'static,
    history: std::sync::Arc<super::providers::codex_chat_history::CodexChatHistoryStore>,
    request: Value,
    usage: Option<SseUsageCollector>,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    async_stream::stream! {
        let mut current_response_id = None;
        futures::pin_mut!(frames);
        while let Some(result) = frames.next().await {
            match result {
                Ok(NativeResponsesFrame { bytes, payload, collect_usage }) => {
                    if let Some(payload) = payload {
                        record_responses_sse_event(
                            &payload, &mut current_response_id, history.as_ref(), &request,
                        ).await;
                        if let Some(collector) = usage.as_ref().filter(|_| collect_usage) {
                            collector.push(payload).await;
                        }
                    }
                    yield Ok(bytes);
                }
                Err(error) => yield Err(error),
            }
        }
    }
}

pub async fn handle_grokbuild_responses(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_responses_for_app(
        state,
        request,
        AppType::GrokBuild,
        "Grok Build",
        "grokbuild",
    )
    .await
}

async fn handle_responses_for_app(
    state: ProxyState,
    request: axum::extract::Request,
    app_type: AppType,
    tag: &'static str,
    app_type_str: &'static str,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let mut headers = parts.headers;
    let mut extensions = parts.extensions;

    if app_type == AppType::Codex {
        let mut fields = codex_request_classification_fields(&headers);
        fields.push(("method", method.to_string()));
        fields.push(("endpoint", endpoint_with_query(&uri, "/responses")));
        super::codex_router_log::append_event("request_classified", &fields);
    }

    // Keep a wall-clock anchor before consuming the body. A locally rejected
    // request can still identify an exact Desktop turn from its verified
    // headers, but must never be treated as a new request or auto-replayed.
    let admission_observed_at_ms = chrono::Utc::now().timestamp_millis();
    let body_bytes = match collect_request_body(req_body).await {
        Ok(bytes) => bytes,
        Err(error) => {
            // Collection only emits InvalidRequest for the deterministic size
            // limit. A body read error may be a client disconnect, not a stop.
            if matches!(error, ProxyError::InvalidRequest(_)) {
                observe_desktop_admission_failure(
                    &app_type,
                    &method,
                    &uri,
                    &headers,
                    admission_observed_at_ms,
                );
            }
            return Err(error);
        }
    };
    let body_bytes = match decode_and_record_codex_inbound_encoding(
        &app_type,
        &mut headers,
        body_bytes,
        &mut extensions,
    ) {
        Ok(bytes) => bytes,
        Err(error) => {
            observe_desktop_admission_failure(
                &app_type,
                &method,
                &uri,
                &headers,
                admission_observed_at_ms,
            );
            return Err(error);
        }
    };
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let mut body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(body) => body,
        Err(error) => {
            observe_desktop_admission_failure(
                &app_type,
                &method,
                &uri,
                &headers,
                admission_observed_at_ms,
            );
            return Err(ProxyError::Internal(format!(
                "Failed to parse request body: {error}"
            )));
        }
    };
    drop(body_bytes);
    let desktop_reasoning = app_type == AppType::Codex
        && super::providers::is_codex_desktop_reasoning_client(
            &headers,
            should_handle_as_codex_client(&headers),
        );

    let endpoint = endpoint_with_query(&uri, "/responses");
    // Capture enough identity before provider selection: circuit-open errors
    // can happen in RequestContext::new, before a context exists to carry the
    // Desktop continuation ledger.
    let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let is_codex_v2_compaction =
        super::forwarder::codex_request_is_v2_compaction(&app_type, &endpoint, &body, &headers);
    let recovery_identity = (app_type == AppType::Codex && !is_codex_v2_compaction)
        .then(|| desktop_recovery_identity(&headers, &body))
        .flatten()
        // A non-streaming request needs its exact turn metadata to contribute
        // evidence. Header-only hints keep their existing streaming scope.
        .filter(|(_, turn_id)| is_stream || turn_id.is_some());
    if let Some((thread_id, _)) = recovery_identity.as_ref() {
        begin_recovery_request(thread_id, &body);
    }
    let mut recovery_context =
        recovery_identity.and_then(|(desktop_thread_id, desktop_turn_id)| {
            let durable_provider_id =
                crate::settings::get_current_provider(&AppType::Codex).unwrap_or_default();
            let durable_provider = (!durable_provider_id.is_empty())
                .then(|| {
                    state
                        .db
                        .get_provider_by_id(&durable_provider_id, "codex")
                        .ok()
                        .flatten()
                })
                .flatten();
            if durable_provider.is_none() && desktop_turn_id.is_none() {
                return None;
            }
            let provider_fingerprint = durable_provider.as_ref().map(provider_fingerprint);
            // A verified exact turn can stop because its provider was removed
            // or misconfigured. Record passive evidence without authorizing
            // automatic continuation against an unknown provider binding.
            let max_recoveries = if is_stream && provider_fingerprint.is_some() {
                crate::settings::get_settings().stream_recovery_budget()
            } else {
                0
            };
            let request_model = request_model_from_body(&body);
            Some(TurnRecoveryContext {
                session_id: crate::proxy::extract_session_id(&headers, &body, "codex").session_id,
                desktop_thread_id,
                desktop_turn_id,
                recovery_id: uuid::Uuid::new_v4().to_string(),
                observed_at_ms: chrono::Utc::now().timestamp_millis(),
                model: request_model.clone(),
                desktop_model: request_model,
                provider_id: durable_provider_id.clone(),
                durable_provider_id,
                provider_fingerprint: provider_fingerprint.unwrap_or_default(),
                desktop_eligible: true,
                max_recoveries,
            })
        });
    let recovery_tracking = recovery_context.as_ref().map(track_turn);

    let is_external_openai_client =
        app_type == AppType::Codex && !should_handle_as_codex_client(&headers);
    let external_api_profile = if is_external_openai_client {
        let profile = match external_openai_api::validate_request(&state.db, &headers) {
            Ok(profile) => profile,
            Err(err) => return Ok(external_openai_api_auth_error_response(err)),
        };
        let requested_model = request_model_from_body(&body);
        if requested_model.starts_with(PROFILE_PREFIX) || requested_model.starts_with(ROLE_PREFIX) {
            return Ok(external_openai_api_route_error_response(&requested_model));
        }
        Some(profile)
    } else {
        None
    };
    let mut role_provider = None;
    if !is_external_openai_client {
        let route = state
            .db
            .get_orchestration_settings()
            .map_err(|error| ProxyError::DatabaseError(error.to_string()))
            .and_then(|settings| {
                orchestration_runtime::resolve_route(
                    &settings,
                    app_type_str,
                    body.get("model").and_then(Value::as_str).unwrap_or(""),
                )
            });
        match route {
            Ok(Some(Route::Profile(profile))) => {
                let result = orchestration_runtime::run_profile(
                    &state,
                    profile,
                    orchestration_runtime::ClientRequest {
                        body: &body,
                        headers: &headers,
                        app: &app_type,
                        app_type: app_type_str,
                        endpoint: &endpoint,
                        is_stream,
                    },
                )
                .await;
                let final_result = finalize_aggressive_recovery(result, recovery_context, None);
                if let Some(tracking) = recovery_tracking {
                    tracking.hand_off_to_stream();
                }
                return final_result;
            }
            Ok(Some(Route::Role(_, role))) => {
                let provider = if role.app_type == ModelApp::Codex && app_type == AppType::Codex {
                    orchestration_runtime::provider_for_role(&state, &role)
                } else {
                    Err(ProxyError::ConfigError(
                        "This orchestration role belongs to a different protocol".into(),
                    ))
                };
                match provider {
                    Ok(provider) => role_provider = Some(provider),
                    Err(error) => {
                        return finalize_aggressive_recovery(Err(error), recovery_context, None)
                    }
                }
                body["model"] = Value::String(role.model);
            }
            Ok(None) => {}
            Err(error) => return finalize_aggressive_recovery(Err(error), recovery_context, None),
        }
    }

    let ctx_result = if is_external_openai_client {
        if let Some(provider) = role_provider {
            RequestContext::new_with_provider(
                &state,
                &body,
                &headers,
                AppType::Codex,
                "Codex",
                "codex",
                provider,
            )
            .await
        } else {
            let external_api_profile = external_api_profile
                .as_ref()
                .expect("external API profile validated before routing");
            let provider = match resolve_external_openai_compatible_provider(
                &state,
                &body,
                external_api_profile,
            )? {
                Some(provider) => provider,
                None => {
                    return Ok(external_openai_api_route_error_response(
                        &request_model_from_body(&body),
                    ))
                }
            };
            RequestContext::new_with_provider(
                &state,
                &body,
                &headers,
                AppType::Codex,
                "Codex",
                "codex",
                provider,
            )
            .await
        }
    } else if let Some(provider) = role_provider {
        RequestContext::new_with_provider(
            &state,
            &body,
            &headers,
            app_type.clone(),
            tag,
            app_type_str,
            provider,
        )
        .await
    } else {
        RequestContext::new(&state, &body, &headers, app_type.clone(), tag, app_type_str).await
    };
    let mut ctx = match ctx_result {
        Ok(ctx) => ctx,
        Err(error) => {
            if let Some(context) = recovery_context {
                handle_recovery_forward_error(context, &error, "provider_selection_failed");
            }
            return Err(error);
        }
    };
    let codex_tool_context = transform_codex_chat::build_codex_tool_context_from_request(&body);
    // Flat-name → {namespace, name} map used to restore the native
    // Responses upstream's function-call names.
    let namespace_restore_map = transform_codex_responses_namespace::namespace_restore_map(&body);
    if let Some(context) = recovery_context.as_mut() {
        context.session_id = ctx.session_id.clone();
        context.model = ctx.request_model.clone();
        context.provider_id = ctx.provider.id.clone();
    }

    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry_body(
            &app_type,
            method,
            &endpoint,
            std::borrow::Cow::Borrowed(&body),
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            if let Some(mut context) = recovery_context {
                context.provider_id = ctx.provider.id.clone();
                handle_recovery_forward_error(context, &err.error, "upstream_request_failed");
            }
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    let stream_reconnect = result.stream_reconnect.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    let response = result.response;
    if let Some(context) = recovery_context.as_mut() {
        context.model = ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone());
        context.provider_id = ctx.provider.id.clone();
    }
    let mut authoritative_http_decision = None;
    let response_result = async {
        let http_recovery = recovery_context
            .as_ref()
            .map(|_| &mut authoritative_http_decision);
        let desktop_reasoning_mapping = desktop_reasoning
            && super::providers::resolve_codex_native_responses_reasoning_projection(
                &ctx.provider,
                &ctx.request_model,
                ctx.outbound_model.as_deref().unwrap_or(&ctx.request_model),
                &state.db,
                chrono::Utc::now().timestamp(),
            ) == crate::protocol_compatibility::ReasoningProjection::RawReasoningText;

        if super::providers::should_convert_codex_responses_to_anthropic(&ctx.provider, &endpoint) {
            return handle_codex_anthropic_to_responses_transform(
                CodexTransformUpstream {
                    response,
                    stream_reconnect,
                },
                &ctx,
                &state,
                is_stream,
                connection_guard,
                codex_tool_context,
                http_recovery,
            )
            .await;
        }

        if let Some(request_body_for_history) =
            codex_messages_history_request(&ctx.provider, &endpoint, body)
        {
            return handle_codex_messages_responses(
                CodexTransformUpstream {
                    response,
                    stream_reconnect,
                },
                &ctx,
                &state,
                is_stream,
                connection_guard,
                request_body_for_history,
            )
            .await;
        }

        if super::providers::should_convert_codex_responses_to_chat(&ctx.provider, &endpoint) {
            return handle_codex_chat_to_responses_transform(
                CodexTransformUpstream {
                    response,
                    stream_reconnect,
                },
                CodexChatToResponsesTransformContext {
                    ctx: &ctx,
                    state: &state,
                    is_stream,
                    is_compaction: is_codex_v2_compaction,
                    connection_guard,
                    tool_context: codex_tool_context,
                    http_recovery,
                },
            )
            .await;
        }

        // xAI native Responses accepts namespace/custom tools only after they are
        // projected to ordinary functions. Always run the inverse on this provider,
        // even when the request had no namespace: custom tool calls still need their
        // event and item semantics restored for Codex.
        if super::providers::provider_needs_responses_namespace_flatten(&ctx.provider) {
            return handle_codex_xai_native_responses_rewrite(
                CodexTransformUpstream {
                    response,
                    stream_reconnect,
                },
                &ctx,
                &state,
                is_stream,
                connection_guard,
                NativeResponsesTools {
                    tool_context: codex_tool_context,
                    namespace_map: namespace_restore_map,
                },
            )
            .await;
        }

        if is_codex_v2_compaction
            && !super::providers::codex_route_supports_responses_compaction(&ctx.provider)
        {
            return handle_codex_native_compaction_fallback(
                response,
                &ctx,
                &state,
                connection_guard,
            )
            .await;
        }

        handle_native_codex_responses(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            &ctx,
            &state,
            is_stream,
            connection_guard,
            desktop_reasoning_mapping,
        )
        .await
    }
    .await;
    let final_result = finalize_aggressive_recovery(
        response_result,
        recovery_context,
        authoritative_http_decision,
    );
    if let Some(tracking) = recovery_tracking {
        tracking.hand_off_to_stream();
    }
    final_result
}

/// 处理 /v1/responses/compact 请求（OpenAI Responses Compact API - Codex CLI 透传）
pub async fn handle_external_responses(
    State(state): State<ProxyState>,
    mut request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    mark_external_openai_headers(request.headers_mut());
    handle_responses(State(state), request).await
}

pub async fn handle_responses_compact(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_responses_compact_for_app(state, request, AppType::Codex, "Codex", "codex").await
}

/// Pass Codex's standalone Alpha Search protocol through without converting it
/// into Chat or Anthropic request shapes.
pub async fn handle_alpha_search(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let mut headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    let body_bytes = decode_codex_request_body(&mut headers, body_bytes)?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::InvalidRequest(format!("Failed to parse request body: {e}")))?;

    let mut ctx =
        RequestContext::new(&state, &body, &headers, AppType::Codex, "Codex", "codex").await?;
    let endpoint = endpoint_with_query(&uri, "/alpha/search");
    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            method,
            &endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, false, &err.error);
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    process_response(
        result.response,
        &ctx,
        &state,
        &CODEX_PARSER_CONFIG,
        connection_guard,
    )
    .await
}

pub async fn handle_grokbuild_responses_compact(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    handle_responses_compact_for_app(
        state,
        request,
        AppType::GrokBuild,
        "Grok Build",
        "grokbuild",
    )
    .await
}

async fn handle_responses_compact_for_app(
    state: ProxyState,
    request: axum::extract::Request,
    app_type: AppType,
    tag: &'static str,
    app_type_str: &'static str,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri;
    let mut headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    let body_bytes = decode_and_record_codex_inbound_encoding(
        &app_type,
        &mut headers,
        body_bytes,
        &mut extensions,
    )?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;
    drop(body_bytes);

    let mut ctx =
        RequestContext::new(&state, &body, &headers, app_type.clone(), tag, app_type_str).await?;
    let endpoint = endpoint_with_query(&uri, "/responses/compact");

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let codex_tool_context = transform_codex_chat::build_codex_tool_context_from_request(&body);
    let namespace_restore_map = transform_codex_responses_namespace::namespace_restore_map(&body);
    let is_codex_v2_compaction =
        super::forwarder::codex_request_is_v2_compaction(&app_type, &endpoint, &body, &headers);

    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry_body(
            &app_type,
            method,
            &endpoint,
            std::borrow::Cow::Borrowed(&body),
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return build_codex_proxy_error_response(&ctx, &endpoint, &err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    let stream_reconnect = result.stream_reconnect.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    let response = result.response;

    if super::providers::should_convert_codex_responses_to_anthropic(&ctx.provider, &endpoint) {
        return handle_codex_anthropic_to_responses_transform(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            &ctx,
            &state,
            is_stream,
            connection_guard,
            codex_tool_context,
            None,
        )
        .await;
    }

    if let Some(request_body_for_history) =
        codex_messages_history_request(&ctx.provider, &endpoint, body)
    {
        return handle_codex_messages_responses(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            &ctx,
            &state,
            is_stream,
            connection_guard,
            request_body_for_history,
        )
        .await;
    }

    if super::providers::should_convert_codex_responses_to_chat(&ctx.provider, &endpoint) {
        return handle_codex_chat_to_responses_transform(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            CodexChatToResponsesTransformContext {
                ctx: &ctx,
                state: &state,
                is_stream,
                is_compaction: is_codex_v2_compaction,
                connection_guard,
                tool_context: codex_tool_context,
                http_recovery: None,
            },
        )
        .await;
    }

    if super::providers::provider_needs_responses_namespace_flatten(&ctx.provider) {
        return handle_codex_xai_native_responses_rewrite(
            CodexTransformUpstream {
                response,
                stream_reconnect,
            },
            &ctx,
            &state,
            false, // Compact keeps its existing explicit SSE contract.
            connection_guard,
            NativeResponsesTools {
                tool_context: codex_tool_context,
                namespace_map: namespace_restore_map,
            },
        )
        .await;
    }

    if is_codex_v2_compaction
        && !super::providers::codex_route_supports_responses_compaction(&ctx.provider)
    {
        return handle_codex_native_compaction_fallback(response, &ctx, &state, connection_guard)
            .await;
    }

    process_response_with_stream_hint(
        response,
        &ctx,
        &state,
        &CODEX_PARSER_CONFIG,
        connection_guard,
        is_stream,
    )
    .await
}

struct NativeResponsesTools {
    tool_context: transform_codex_chat::CodexToolContext,
    namespace_map:
        std::collections::HashMap<String, transform_codex_responses_namespace::NamespacedName>,
}

/// Response handler for xAI native Responses, restoring namespace identities
/// and custom-tool semantics projected on the request side. Error bodies pass
/// through unchanged. Usage is collected exactly as `process_response` would.
async fn handle_codex_xai_native_responses_rewrite(
    upstream: CodexTransformUpstream,
    ctx: &RequestContext,
    state: &ProxyState,
    request_is_streaming: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    tools: NativeResponsesTools,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    let NativeResponsesTools {
        tool_context,
        namespace_map,
    } = tools;
    let status = response.status();

    // Error bodies (and any non-SSE, non-success response) never contain
    // restorable function calls; hand them to the generic passthrough so error
    // shape and usage handling stay identical to the untransformed path.
    if !status.is_success() {
        return process_response(response, ctx, state, &CODEX_PARSER_CONFIG, connection_guard)
            .await;
    }

    let (response, is_sse) = prepare_native_codex_responses_stream(
        response,
        request_is_streaming,
        ctx.streaming_timeout_config(),
    )
    .await;
    if is_sse {
        let response_headers = response.headers().clone();
        let resilient_stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            Some(StreamLogContext {
                request_trace: ctx.request_health_trace.clone(),
                session_id: ctx.session_id.clone(),
                model: ctx
                    .outbound_model
                    .clone()
                    .unwrap_or_else(|| ctx.request_model.clone()),
                provider_id: ctx.provider.id.clone(),
            }),
            ctx.app_config.capacity_retry_enabled,
        );
        let restore_stream =
            transform_codex_responses_xai_sanitize::create_xai_native_responses_sse_stream(
                resilient_stream,
                tool_context,
                namespace_map,
            );
        return process_rebuilt_native_codex_responses_stream(
            status,
            response_headers,
            restore_stream,
            ctx,
            state,
            connection_guard,
        )
        .await;
    }

    // Non-streaming: restore the flattened function-call names in the full body,
    // then account usage from the (restore-neutral) Responses payload.
    let _connection_guard = connection_guard;
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    strip_hop_by_hop_response_headers(&mut response_headers);

    // Restore names when the body parses as JSON; otherwise pass the bytes
    // through untouched (a native Responses non-stream body is always JSON, so
    // this only guards against a malformed upstream).
    let restored_bytes = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(mut value) => {
            transform_codex_responses_xai_sanitize::rewrite_xai_native_response_value(
                &mut value,
                &tool_context,
                &namespace_map,
            );
            if let Some(usage) =
                TokenUsage::from_codex_response_auto(&value).filter(TokenUsage::has_billable_tokens)
            {
                let model = value
                    .get("model")
                    .and_then(|m| m.as_str())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .or_else(|| ctx.outbound_model.clone())
                    .unwrap_or_else(|| ctx.request_model.clone());
                let request_model = ctx.request_model.clone();
                let outbound_model = ctx
                    .outbound_model
                    .clone()
                    .unwrap_or_else(|| ctx.request_model.clone());
                let app_type_str = ctx.app_type_str;
                tokio::spawn({
                    let state = state.clone();
                    let provider_id = ctx.provider.id.clone();
                    let session_id = ctx.session_id.clone();
                    let latency_ms = ctx.latency_ms();
                    async move {
                        log_usage(
                            &state,
                            &provider_id,
                            app_type_str,
                            &model,
                            &request_model,
                            &outbound_model,
                            usage,
                            latency_ms,
                            None,
                            false,
                            status.as_u16(),
                            Some(session_id),
                        )
                        .await;
                    }
                });
            }
            match serde_json::to_vec(&value) {
                Ok(bytes) => Bytes::from(bytes),
                Err(e) => {
                    log::error!("[{}] 序列化 namespace 还原响应失败: {e}", ctx.tag);
                    body_bytes
                }
            }
        }
        Err(_) => body_bytes,
    };

    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    response_headers.remove(axum::http::header::CONTENT_TYPE);

    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    builder
        .body(axum::body::Body::from(restored_bytes))
        .map_err(|e| {
            log::error!("[{}] 构建 namespace 还原响应失败: {e}", ctx.tag);
            ProxyError::Internal(format!("Failed to build response: {e}"))
        })
}

/// Client-facing and upstream model identities for a Codex chat request.
#[derive(Clone, Copy)]
struct CodexChatModelNames<'a> {
    public: &'a str,
    upstream: &'a str,
}

#[cfg(test)]
fn create_codex_chat_sse_stream_from_verified_profile<E: std::error::Error + Send + 'static>(
    stream: impl futures::Stream<Item = Result<Bytes, E>> + Send + 'static,
    tool_context: transform_codex_chat::CodexToolContext,
    provider: &crate::provider::Provider,
    public_model: &str,
    upstream_model: &str,
    db: std::sync::Arc<crate::database::Database>,
    now: i64,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send {
    create_codex_chat_sse_stream_from_verified_profile_for_client(
        stream,
        tool_context,
        provider,
        CodexChatModelNames {
            public: public_model,
            upstream: upstream_model,
        },
        db,
        now,
        false,
    )
}

fn create_codex_chat_sse_stream_from_verified_profile_for_client<
    E: std::error::Error + Send + 'static,
>(
    stream: impl futures::Stream<Item = Result<Bytes, E>> + Send + 'static,
    tool_context: transform_codex_chat::CodexToolContext,
    provider: &crate::provider::Provider,
    models: CodexChatModelNames<'_>,
    db: std::sync::Arc<crate::database::Database>,
    now: i64,
    desktop_client: bool,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send {
    let reasoning_projection = super::providers::adapt_codex_reasoning_projection_for_desktop(
        super::providers::resolve_codex_chat_reasoning_projection(
            provider,
            models.public,
            models.upstream,
            db.as_ref(),
            now,
        ),
        desktop_client,
    );
    let observation = load_runtime_observation_profile(
        provider,
        models.public,
        models.upstream,
        db.as_ref(),
        now,
    )
    .map(|(target, profile)| (target, profile, db));
    let stream = capture_chat_sse_stream(stream, move |observed| {
        if let Some((target, profile, db)) = observation {
            observe_and_expire_protocol_profile(db.as_ref(), &target, &profile, &observed, now);
        }
    });
    create_responses_sse_stream_from_chat_with_context_and_projection(
        stream,
        tool_context,
        reasoning_projection,
    )
}

#[cfg(test)]
fn chat_completion_to_response_from_verified_profile(
    body: Value,
    tool_context: &transform_codex_chat::CodexToolContext,
    provider: &crate::provider::Provider,
    public_model: &str,
    upstream_model: &str,
    db: &crate::database::Database,
    now: i64,
) -> Result<Value, ProxyError> {
    chat_completion_to_response_from_verified_profile_for_client(
        body,
        tool_context,
        provider,
        CodexChatModelNames {
            public: public_model,
            upstream: upstream_model,
        },
        db,
        now,
        false,
    )
}

fn chat_completion_to_response_from_verified_profile_for_client(
    body: Value,
    tool_context: &transform_codex_chat::CodexToolContext,
    provider: &crate::provider::Provider,
    models: CodexChatModelNames<'_>,
    db: &crate::database::Database,
    now: i64,
    desktop_client: bool,
) -> Result<Value, ProxyError> {
    observe_codex_chat_json_profile(provider, models.public, models.upstream, db, &body, now);
    let reasoning_projection = super::providers::adapt_codex_reasoning_projection_for_desktop(
        super::providers::resolve_codex_chat_reasoning_projection(
            provider,
            models.public,
            models.upstream,
            db,
            now,
        ),
        desktop_client,
    );
    transform_codex_chat::chat_completion_to_response_with_context_and_projection(
        body,
        tool_context,
        reasoning_projection,
    )
}

fn load_runtime_observation_profile(
    provider: &crate::provider::Provider,
    public_model: &str,
    upstream_model: &str,
    db: &crate::database::Database,
    now: i64,
) -> Option<(
    crate::protocol_compatibility::ProbeTargetKey,
    ProtocolCompatibilityRecord,
)> {
    let target = super::providers::resolve_codex_chat_protocol_target(
        provider,
        public_model,
        upstream_model,
    )?;
    let profile = db
        .get_protocol_compatibility_result(&target)
        .ok()
        .flatten()?;
    if profile.probe_version != crate::protocol_compatibility::PROBE_PROFILE_VERSION
        || profile.expires_at < now
        || profile.result.readiness != crate::protocol_compatibility::ProbeReadiness::Verified
        || profile.result.selected_transport
            != Some(crate::protocol_compatibility::TransportKind::OpenAiChat)
    {
        return None;
    }
    Some((target, profile))
}

fn observe_codex_chat_json_profile(
    provider: &crate::provider::Provider,
    public_model: &str,
    upstream_model: &str,
    db: &crate::database::Database,
    body: &Value,
    now: i64,
) {
    let Some((target, profile)) =
        load_runtime_observation_profile(provider, public_model, upstream_model, db, now)
    else {
        return;
    };
    let observed = capture_chat_json_shape(body);
    observe_and_expire_protocol_profile(db, &target, &profile, &observed, now);
}

// Inspect only explicit terminal JSON, before a protocol adapter reduces it
// to an untyped transform error or synthetic stream terminal.
fn adapted_terminal_json_forward_error(value: &Value) -> Option<ProxyError> {
    let event = value.get("type").and_then(Value::as_str).unwrap_or("error");
    let status = value.get("status").and_then(Value::as_str);
    if value.get("error").is_some_and(|error| !error.is_null())
        || matches!(
            event,
            "error"
                | "response.failed"
                | "response.cancelled"
                | "response.canceled"
                | "response.aborted"
        )
        || matches!(
            status,
            Some("failed" | "cancelled" | "canceled" | "aborted")
        )
    {
        return terminal_outcome_forward_error(event, value);
    }
    None
}

struct CodexTransformUpstream {
    response: super::hyper_client::ProxyResponse,
    stream_reconnect: Option<StreamReconnector>,
}

struct CodexChatToResponsesTransformContext<'a> {
    ctx: &'a RequestContext,
    state: &'a ProxyState,
    is_stream: bool,
    is_compaction: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    tool_context: transform_codex_chat::CodexToolContext,
    http_recovery: Option<&'a mut Option<RecoveryDecision>>,
}

async fn handle_codex_chat_to_responses_transform(
    upstream: CodexTransformUpstream,
    transform: CodexChatToResponsesTransformContext<'_>,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    let CodexChatToResponsesTransformContext {
        ctx,
        state,
        is_stream,
        is_compaction,
        connection_guard,
        tool_context,
        http_recovery,
    } = transform;
    let status = response.status();
    let hosted_tool_loop_response = response.headers().contains_key(HOSTED_TOOL_LOOP_HEADER);
    let hosted_tool_stream_response = response
        .headers()
        .contains_key(HOSTED_TOOL_STREAM_RESPONSE_HEADER);

    if !status.is_success() {
        // 上游 Chat 错误体形状与 Responses 不一致（如 MiniMax 的 base_resp、自定义 detail 字段）；
        // 直接透传会让 Codex 客户端无法识别错误码。这里统一转换为 Responses 风格
        // `{"error": {message, type, code, param}}`，保留原始 HTTP 状态码。
        return handle_codex_chat_error_response(response, ctx, status, http_recovery).await;
    }

    if is_stream && hosted_tool_stream_response {
        let mut headers = response.headers().clone();
        headers.remove(HOSTED_TOOL_STREAM_RESPONSE_HEADER);
        headers.remove(HOSTED_TOOL_LOOP_HEADER);
        headers.remove(axum::http::header::CONTENT_LENGTH);
        headers.remove(axum::http::header::CONTENT_ENCODING);
        headers.remove(axum::http::header::TRANSFER_ENCODING);
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        );
        let stream =
            record_responses_sse_stream(response.bytes_stream(), state.codex_chat_history.clone());
        let usage_collector =
            create_transformed_usage_collector(ctx, state, status.as_u16(), &CODEX_PARSER_CONFIG);
        let logged_stream = create_logged_passthrough_stream(
            stream,
            ctx.tag,
            usage_collector,
            ctx.streaming_timeout_config(),
            connection_guard,
        );
        let body = axum::body::Body::from_stream(logged_stream);
        return Ok((headers, body).into_response());
    }

    if is_compaction {
        let body_timeout =
            if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
                std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
            } else {
                std::time::Duration::ZERO
            };
        let (response_headers, status, body_bytes) =
            read_decoded_body(response, ctx.tag, body_timeout).await?;
        let body_str = String::from_utf8_lossy(&body_bytes);
        let chat_response: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value) => value,
            Err(_) if body_looks_like_sse(&body_str) => {
                log::warn!("[Codex] 上游对 compact 请求返回未标记 SSE，按 Chat SSE 聚合");
                chat_sse_to_response_value(&body_str)?
            }
            Err(e) => {
                return Err(upstream_body_parse_error(
                    "Failed to parse upstream chat response",
                    &e,
                    &response_headers,
                    &body_str,
                ));
            }
        };
        let responses_response =
            transform_codex_chat::chat_completion_to_response_with_context_and_projection(
                chat_response,
                &tool_context,
                crate::protocol_compatibility::ReasoningProjection::None,
            )
            .map_err(|e| {
                log::error!("[Codex] Chat → Responses 响应转换失败: {e}");
                e
            })?;
        let compaction_response =
            transform_codex_chat::responses_to_compaction_response(responses_response)?;
        state
            .codex_chat_history
            .record_response(&compaction_response)
            .await;

        if let Some(usage) = TokenUsage::from_codex_response_auto(&compaction_response)
            .filter(TokenUsage::has_billable_tokens)
        {
            let model = compaction_response
                .get("model")
                .and_then(|m| m.as_str())
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .or_else(|| ctx.outbound_model.clone())
                .unwrap_or_else(|| ctx.request_model.clone());
            let request_model = ctx.request_model.clone();
            let outbound_model = ctx
                .outbound_model
                .clone()
                .unwrap_or_else(|| ctx.request_model.clone());
            let app_type_str = ctx.app_type_str;
            tokio::spawn({
                let state = state.clone();
                let provider_id = ctx.provider.id.clone();
                let session_id = ctx.session_id.clone();
                let latency_ms = ctx.latency_ms();
                async move {
                    log_usage(
                        &state,
                        &provider_id,
                        app_type_str,
                        &model,
                        &request_model,
                        &outbound_model,
                        usage,
                        latency_ms,
                        None,
                        false,
                        status.as_u16(),
                        Some(session_id),
                    )
                    .await;
                }
            });
        }

        let sse = responses_response_to_compaction_sse(&compaction_response)?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        );
        return Ok((headers, axum::body::Body::from(sse)).into_response());
    }

    let upstream_model = ctx.outbound_model.as_deref().unwrap_or(&ctx.request_model);
    let projection_now = chrono::Utc::now().timestamp();

    if (is_stream || response.is_sse()) && !hosted_tool_loop_response {
        let log_context = StreamLogContext {
            request_trace: ctx.request_health_trace.clone(),
            session_id: ctx.session_id.clone(),
            model: upstream_model.to_string(),
            provider_id: ctx.provider.id.clone(),
        };
        let (stream_reconnect, retry_window) =
            StreamReconnector::for_codex_chat_responses(stream_reconnect);
        let stream = create_resilient_chat_sse_stream_with_context(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            Some(log_context),
        );
        let sse_stream = create_codex_chat_sse_stream_from_verified_profile_for_client(
            stream,
            tool_context,
            &ctx.provider,
            CodexChatModelNames {
                public: &ctx.request_model,
                upstream: upstream_model,
            },
            state.db.clone(),
            projection_now,
            ctx.codex_desktop_reasoning,
        );
        let sse_stream = observe_codex_responses_retry_events(sse_stream, retry_window);
        let sse_stream = record_responses_sse_stream(sse_stream, state.codex_chat_history.clone());

        let usage_collector =
            create_transformed_usage_collector(ctx, state, status.as_u16(), &CODEX_PARSER_CONFIG);

        let logged_stream = create_logged_passthrough_stream(
            sse_stream,
            ctx.tag,
            usage_collector,
            ctx.streaming_timeout_config(),
            connection_guard,
        );

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "Content-Type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "Cache-Control",
            axum::http::HeaderValue::from_static("no-cache"),
        );

        let body = axum::body::Body::from_stream(logged_stream);
        return Ok((headers, body).into_response());
    }

    let _connection_guard = connection_guard;
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let chat_response: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        // 与 Claude 侧 handle_claude_transform 对称的兜底嗅探（#2234）：
        // 上游对 stream:false 返回未标记 Content-Type 的 SSE 体时按 SSE 聚合。
        Err(_) if body_looks_like_sse(&body_str) => {
            log::warn!("[Codex] 上游对非流请求返回未标记的 SSE 体，按 Chat SSE 聚合兜底");
            // 聚合也失败时：服务端日志只记录长度，并给客户端错误附带现场诊断（C7）
            chat_sse_to_response_value(&body_str).map_err(|e| {
                log::error!(
                    "[Codex] SSE 聚合兜底失败: {e}, body_bytes={}",
                    body_bytes.len()
                );
                aggregate_fallback_error(e, &response_headers, &body_str)
            })?
        }
        Err(e) => {
            log::error!(
                "[Codex] 解析 Chat 上游响应失败: {e}, body_bytes={}",
                body_bytes.len()
            );
            return Err(upstream_body_parse_error(
                "Failed to parse upstream chat response",
                &e,
                &response_headers,
                &body_str,
            ));
        }
    };
    if let Some(error) = adapted_terminal_json_forward_error(&chat_response) {
        return Err(error);
    }
    let responses_response = chat_completion_to_response_from_verified_profile_for_client(
        chat_response,
        &tool_context,
        &ctx.provider,
        CodexChatModelNames {
            public: &ctx.request_model,
            upstream: upstream_model,
        },
        state.db.as_ref(),
        projection_now,
        ctx.codex_desktop_reasoning,
    )
    .map_err(|e| {
        log::error!("[Codex] Chat → Responses 响应转换失败: {e}");
        e
    })?;
    state
        .codex_chat_history
        .record_response(&responses_response)
        .await;

    // 上游非流式 Chat 省略 usage 时，chat_usage_to_responses_usage 会合成全 0 usage
    // (transform_codex_chat.rs:1581)，from_codex_response 对 input/output 字段存在(哪怕=0)
    // 即返回 Some。用 has_billable_tokens 闸门跳过全 0，避免空行虚增请求数——与流式分支
    // 及 Claude transform handler 的 skip 行为对齐。
    if let Some(usage) = TokenUsage::from_codex_response_auto(&responses_response)
        .filter(TokenUsage::has_billable_tokens)
    {
        let model = responses_response
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| ctx.outbound_model.clone())
            .unwrap_or_else(|| ctx.request_model.clone());
        let request_model = ctx.request_model.clone();
        let outbound_model = ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone());
        let app_type_str = ctx.app_type_str;
        tokio::spawn({
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let session_id = ctx.session_id.clone();
            let latency_ms = ctx.latency_ms();
            async move {
                log_usage(
                    &state,
                    &provider_id,
                    app_type_str,
                    &model,
                    &request_model,
                    &outbound_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                    Some(session_id),
                )
                .await;
            }
        });
    }

    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    // Builder::header 是 append 语义；不先 remove 会和上游 Content-Type 双发。
    response_headers.remove(axum::http::header::CONTENT_TYPE);

    if is_stream && hosted_tool_loop_response {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "Content-Type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "Cache-Control",
            axum::http::HeaderValue::from_static("no-cache"),
        );
        // 客户端仍要求 SSE 时，合成完整的 Responses 事件生命周期
        // （created → in_progress → output items → completed），而不是只发
        // 一个 response.completed——Codex 需要 created 之前的增量事件才会把
        // 这次响应记录为正常的 assistant turn。
        let body = axum::body::Body::from(responses_response_to_full_sse(&responses_response)?);
        return Ok((headers, body).into_response());
    }

    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );

    let response_body = serde_json::to_vec(&responses_response).map_err(|e| {
        log::error!("[Codex] 序列化 Responses 响应失败: {e}");
        ProxyError::TransformError(format!("Failed to serialize responses response: {e}"))
    })?;

    builder
        .body(axum::body::Body::from(response_body))
        .map_err(|e| {
            log::error!("[Codex] 构建 Responses 响应失败: {e}");
            ProxyError::Internal(format!("Failed to build response: {e}"))
        })
}

/// Response-transform handler for the Codex (Responses) ↔ Anthropic Messages gateway.
///
/// Parallel to `handle_codex_chat_to_responses_transform`: the upstream speaks
/// Anthropic Messages, and this converts the response back into the Responses form
/// Codex expects (both streaming and non-streaming). Error bodies reuse
/// `handle_codex_chat_error_response` (whose extraction logic also works for
/// Anthropic's `{"error":{type,message}}`). It does not involve codex_chat_history
/// (tool ids round-trip natively through Anthropic).
async fn handle_codex_anthropic_to_responses_transform(
    upstream: CodexTransformUpstream,
    ctx: &RequestContext,
    state: &ProxyState,
    is_stream: bool,
    connection_guard: Option<ActiveConnectionGuard>,
    codex_tool_context: transform_codex_chat::CodexToolContext,
    http_recovery: Option<&mut Option<RecoveryDecision>>,
) -> Result<axum::response::Response, ProxyError> {
    let CodexTransformUpstream {
        response,
        stream_reconnect,
    } = upstream;
    let status = response.status();

    if !status.is_success() {
        return handle_codex_chat_error_response(response, ctx, status, http_recovery).await;
    }

    // Preserve live streaming when the gateway marks SSE correctly or omits an
    // explicit JSON media type. Explicit JSON is buffered below so 2xx error
    // envelopes and gateways that ignore stream:true can be converted faithfully.
    if response.is_sse() || (is_stream && !response.is_json()) {
        let log_context = StreamLogContext {
            request_trace: ctx.request_health_trace.clone(),
            session_id: ctx.session_id.clone(),
            model: ctx
                .outbound_model
                .clone()
                .unwrap_or_else(|| ctx.request_model.clone()),
            provider_id: ctx.provider.id.clone(),
        };
        let (stream_reconnect, retry_window) =
            StreamReconnector::for_codex_responses(stream_reconnect);
        let stream = create_resilient_anthropic_upstream_sse_stream(
            Box::pin(response.bytes_stream()),
            stream_reconnect,
            ctx.app_config.capacity_retry_enabled,
            Some(log_context.clone()),
        );
        let sse_stream =
            create_responses_sse_stream_from_anthropic_with_context(stream, codex_tool_context);
        let sse_stream = observe_codex_responses_retry_events(sse_stream, retry_window);
        let sse_stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(sse_stream),
            None,
            Some(log_context),
            false,
        );
        return build_codex_anthropic_sse_response(
            sse_stream,
            ctx,
            state,
            status,
            connection_guard,
        );
    }

    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let anthropic_response: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        // Fallback sniffing symmetric to the chat / claude side (#2234): when the
        // upstream returns an Anthropic SSE body with an unmarked Content-Type,
        // aggregate it back into a message before continuing the conversion.
        Err(_) if body_looks_like_sse(&body_str) => {
            log::warn!("[Codex] Upstream returned an unmarked Anthropic SSE body, falling back to aggregation");
            transform_codex_anthropic::anthropic_sse_to_message_value(&body_str).map_err(|e| {
                log::error!("[Codex] Failed to aggregate Anthropic SSE body: {e}");
                e
            })?
        }
        Err(e) => {
            log::error!(
                "[Codex] Failed to parse Anthropic upstream response: {e}, body_bytes={}",
                body_bytes.len()
            );
            return Err(upstream_body_parse_error(
                "Failed to parse upstream anthropic response",
                &e,
                &response_headers,
                &body_str,
            ));
        }
    };

    if let Some(error) = adapted_terminal_json_forward_error(&anthropic_response) {
        return Err(error);
    }
    if is_stream {
        let events =
            responses_sse_events_from_anthropic_message(&anthropic_response, codex_tool_context);
        let sse_stream = futures::stream::iter(events.into_iter().map(Ok::<Bytes, std::io::Error>));
        return build_codex_anthropic_sse_response(
            sse_stream,
            ctx,
            state,
            status,
            connection_guard,
        );
    }

    let _connection_guard = connection_guard;
    let responses_response =
        transform_codex_anthropic::anthropic_response_to_responses_with_context(
            anthropic_response,
            &codex_tool_context,
        )
        .map_err(|e| {
            log::error!("[Codex] Failed to convert Anthropic response to Responses: {e}");
            e
        })?;

    if let Some(usage) = TokenUsage::from_codex_response_auto(&responses_response)
        .filter(TokenUsage::has_billable_tokens)
    {
        let model = responses_response
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| ctx.outbound_model.clone())
            .unwrap_or_else(|| ctx.request_model.clone());
        let request_model = ctx.request_model.clone();
        let outbound_model = ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone());
        let app_type_str = ctx.app_type_str;
        tokio::spawn({
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let session_id = ctx.session_id.clone();
            let latency_ms = ctx.latency_ms();
            async move {
                log_usage(
                    &state,
                    &provider_id,
                    app_type_str,
                    &model,
                    &request_model,
                    &outbound_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                    Some(session_id),
                )
                .await;
            }
        });
    }

    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    response_headers.remove(axum::http::header::CONTENT_TYPE);

    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );

    let response_body = serde_json::to_vec(&responses_response).map_err(|e| {
        log::error!("[Codex] Failed to serialize Responses response: {e}");
        ProxyError::TransformError(format!("Failed to serialize responses response: {e}"))
    })?;

    builder
        .body(axum::body::Body::from(response_body))
        .map_err(|e| {
            log::error!("[Codex] Failed to build Responses response: {e}");
            ProxyError::Internal(format!("Failed to build response: {e}"))
        })
}

fn build_codex_anthropic_sse_response(
    sse_stream: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    ctx: &RequestContext,
    state: &ProxyState,
    status: StatusCode,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Result<axum::response::Response, ProxyError> {
    let usage_collector =
        create_transformed_usage_collector(ctx, state, status.as_u16(), &CODEX_PARSER_CONFIG);

    let logged_stream = create_logged_passthrough_stream(
        sse_stream,
        ctx.tag,
        usage_collector,
        ctx.streaming_timeout_config(),
        connection_guard,
    );

    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "Content-Type",
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        "Cache-Control",
        axum::http::HeaderValue::from_static("no-cache"),
    );

    let body = axum::body::Body::from_stream(logged_stream);
    Ok((headers, body).into_response())
}

/// 把非流式 Responses JSON 包装成最小 Responses SSE 完成事件。
///
/// 参数:
/// - `response`: 已完成的 Responses JSON。
///
/// 返回:
/// - 可以直接返回给 Codex 流式客户端的 SSE 字节。
///
/// 副作用:
/// - 无。该函数只序列化最终响应，不重新解释输出内容。
fn responses_response_to_completed_sse(response: &Value) -> Result<Bytes, ProxyError> {
    let payload = serde_json::to_string(&json!({
        "type": "response.completed",
        "response": response
    }))
    .map_err(|e| ProxyError::TransformError(format!("Failed to serialize Responses SSE: {e}")))?;

    Ok(Bytes::from(format!(
        "event: response.completed\ndata: {payload}\n\n"
    )))
}

/// 提取缓冲 Responses item 的 tool arguments 字符串。
///
/// Chat→Responses 转换对 function_call 存 JSON 字符串，对 tool_search_call 存
/// 已解析对象；流式转换器发送 `function_call_arguments.done` 时统一用字符串。
fn buffered_tool_call_arguments(item: &Value) -> String {
    match item.get("arguments") {
        Some(Value::String(value)) => value.clone(),
        Some(value) => serde_json::to_string(value).unwrap_or_default(),
        None => String::new(),
    }
}

/// 构造缓冲 tool item 的 `output_item.added` 形态。
///
/// 真实流式转换器先发 `in_progress` item（arguments/input 为空），完成后再发完整
/// `output_item.done`。缓冲重放也沿用这一状态迁移，避免客户端把 added 当成已结束。
fn buffered_tool_call_added_item(item: &Value, item_type: &str) -> Value {
    let mut added = item.clone();
    if let Some(obj) = added.as_object_mut() {
        obj.insert("status".to_string(), json!("in_progress"));
        match item_type {
            "function_call" => {
                obj.insert("arguments".to_string(), json!(""));
            }
            "custom_tool_call" => {
                obj.insert("input".to_string(), json!(""));
            }
            "tool_search_call" => {
                obj.insert("arguments".to_string(), json!({}));
            }
            _ => {}
        }
    }
    added
}

/// 把非流式 Responses JSON 展开成完整的 Responses SSE 事件生命周期。
///
/// 客户端声明 `stream: true` 但上游因 hosted 工具循环走缓冲路径时，只回一个
/// `response.completed` 会让 Codex 无法把响应记为正常的 assistant turn（issue #24）。
/// 这里按流式语义重放：`response.created` → `response.in_progress` → 每个 output
/// item 的 `output_item.added` → 内容增量/done → `response.completed`，与
/// `streaming_codex_chat` 转换器的输出形状保持一致。
///
/// 参数:
/// - `response`: 已完成的 Responses JSON（`transform_codex_chat` 转换结果）。
///
/// 返回:
/// - 可直接返回给 Codex 流式客户端的完整 SSE 事件序列。
///
/// 副作用:
/// - 无。
fn responses_response_to_full_sse(response: &Value) -> Result<Bytes, ProxyError> {
    use super::providers::codex_responses_sse::{
        custom_tool_call_input_delta, custom_tool_call_input_done, function_call_arguments_done,
        message_close, message_content_part_added, message_item_added, output_item_added,
        output_item_done, output_text_delta, reasoning_close, reasoning_item_added,
        reasoning_summary_part_added, reasoning_summary_text_delta, response_completed,
        response_created, response_in_progress,
    };

    let mut events: Vec<Bytes> = Vec::new();
    let base = json!({
        "id": response.get("id").cloned().unwrap_or_else(|| json!("resp_ccswitch")),
        "object": "response",
        "created_at": response.get("created_at").cloned().unwrap_or_else(|| json!(0)),
        "status": "in_progress",
        "model": response.get("model").cloned().unwrap_or_else(|| json!("")),
        "output": [],
        "usage": response.get("usage").cloned().unwrap_or_else(|| json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "total_tokens": 0,
            "output_tokens_details": { "reasoning_tokens": 0 }
        }))
    });
    events.push(response_created(&base));
    events.push(response_in_progress(&base));

    let mut output_index: u32 = 0;
    if let Some(items) = response.get("output").and_then(|v| v.as_array()) {
        for item in items {
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let item_id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            match item_type {
                "message" => {
                    let text = item
                        .pointer("/content/0/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    // 与 streaming_codex_chat 的增量路径保持一致：
                    // added(in_progress) → content part → 一次性 delta → close。
                    events.push(message_item_added(output_index, &item_id));
                    events.push(message_content_part_added(output_index, &item_id));
                    if !text.is_empty() {
                        events.push(output_text_delta(output_index, &item_id, text));
                    }
                    events.extend(message_close(output_index, &item_id, text).0);
                }
                "reasoning" => {
                    let text = item
                        .pointer("/summary/0/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    events.push(reasoning_item_added(output_index, &item_id));
                    events.push(reasoning_summary_part_added(output_index, &item_id));
                    if !text.is_empty() {
                        events.push(reasoning_summary_text_delta(output_index, &item_id, text));
                    }
                    events.extend(reasoning_close(output_index, &item_id, text).0);
                }
                "function_call" => {
                    let arguments = buffered_tool_call_arguments(item);
                    events.push(output_item_added(
                        output_index,
                        &buffered_tool_call_added_item(item, item_type),
                    ));
                    events.push(function_call_arguments_done(
                        output_index,
                        &item_id,
                        &arguments,
                    ));
                    events.push(output_item_done(output_index, item));
                }
                "custom_tool_call" => {
                    let input = item.get("input").and_then(|v| v.as_str()).unwrap_or("");
                    events.push(output_item_added(
                        output_index,
                        &buffered_tool_call_added_item(item, item_type),
                    ));
                    if !input.is_empty() {
                        events.push(custom_tool_call_input_delta(output_index, &item_id, input));
                    }
                    events.push(custom_tool_call_input_done(output_index, &item_id, input));
                    events.push(output_item_done(output_index, item));
                }
                "tool_search_call" => {
                    let arguments = buffered_tool_call_arguments(item);
                    events.push(output_item_added(
                        output_index,
                        &buffered_tool_call_added_item(item, item_type),
                    ));
                    events.push(function_call_arguments_done(
                        output_index,
                        &item_id,
                        &arguments,
                    ));
                    events.push(output_item_done(output_index, item));
                }
                _ => {
                    // 未知 item 只保证 added + done，不让客户端卡在 in_progress。
                    events.push(output_item_added(output_index, item));
                    events.push(output_item_done(output_index, item));
                }
            }
            output_index += 1;
        }
    }

    events.push(response_completed(response));

    Ok(Bytes::from(
        events
            .iter()
            .map(|event| String::from_utf8_lossy(event).into_owned())
            .collect::<String>(),
    ))
}

/// Wrap a completed Responses value as an SSE stream containing exactly one
/// compaction output item followed by `response.completed`.
fn responses_response_to_compaction_sse(response: &Value) -> Result<Bytes, ProxyError> {
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProxyError::TransformError("Compaction response is missing output".to_string())
        })?;
    let item = output
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
        .ok_or_else(|| {
            ProxyError::TransformError(
                "Compaction response does not contain a compaction output item".to_string(),
            )
        })?;
    let done_payload = serde_json::to_string(&json!({
        "type": "response.output_item.done",
        "item": item,
    }))
    .map_err(|e| ProxyError::TransformError(format!("Failed to serialize compaction SSE: {e}")))?;
    let completed = responses_response_to_completed_sse(response)?;
    let mut bytes = format!("event: response.output_item.done\ndata: {done_payload}\n\n");
    bytes.push_str(&String::from_utf8_lossy(&completed));
    Ok(Bytes::from(bytes))
}

/// Buffer a native Responses compaction response from a provider that does not
/// implement Codex remote compaction v2, then return Codex the single compaction
/// item it requires. The upstream request remains on the Responses wire; only the
/// response shape is adapted.
async fn handle_codex_native_compaction_fallback(
    response: super::hyper_client::ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Result<axum::response::Response, ProxyError> {
    let status = response.status();
    if !status.is_success() {
        return process_response(response, ctx, state, &CODEX_PARSER_CONFIG, connection_guard)
            .await;
    }

    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (response_headers, status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;
    let body_str = String::from_utf8_lossy(&body_bytes);
    let upstream_response: Value = match serde_json::from_slice(&body_bytes) {
        Ok(value) => value,
        Err(_) if body_looks_like_sse(&body_str) => responses_sse_to_response_value(&body_str)?,
        Err(e) => {
            return Err(upstream_body_parse_error(
                "Failed to parse upstream responses body",
                &e,
                &response_headers,
                &body_str,
            ));
        }
    };

    let has_native_compaction = upstream_response
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|output| {
            output
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
        });
    let compaction_response = if has_native_compaction {
        upstream_response
    } else {
        transform_codex_chat::responses_to_compaction_response(upstream_response)?
    };
    state
        .codex_chat_history
        .record_response(&compaction_response)
        .await;

    if let Some(usage) = TokenUsage::from_codex_response_auto(&compaction_response)
        .filter(TokenUsage::has_billable_tokens)
    {
        let model = compaction_response
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| ctx.outbound_model.clone())
            .unwrap_or_else(|| ctx.request_model.clone());
        let request_model = ctx.request_model.clone();
        let outbound_model = ctx
            .outbound_model
            .clone()
            .unwrap_or_else(|| ctx.request_model.clone());
        let app_type_str = ctx.app_type_str;
        tokio::spawn({
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let session_id = ctx.session_id.clone();
            let latency_ms = ctx.latency_ms();
            async move {
                log_usage(
                    &state,
                    &provider_id,
                    app_type_str,
                    &model,
                    &request_model,
                    &outbound_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                    Some(session_id),
                )
                .await;
            }
        });
    }

    let sse = responses_response_to_compaction_sse(&compaction_response)?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    Ok((headers, axum::body::Body::from(sse)).into_response())
}

/// 把上游 Chat Completions 的错误响应转换为 Responses API 错误形状。
///
/// 与正常响应分支配套：正常响应已经被改写成 Responses 形式，错误响应若仍保留
/// Chat 错误体（如 MiniMax 的 `{"base_resp": {"status_code": 2013}}`），Codex
/// 客户端的错误处理就无法对齐字段。这里读取上游 body、规整成
/// `{"error": {message, type, code, param}}` 并保留原始 HTTP 状态码。
async fn handle_codex_chat_error_response(
    response: super::hyper_client::ProxyResponse,
    ctx: &RequestContext,
    status: axum::http::StatusCode,
    http_recovery: Option<&mut Option<RecoveryDecision>>,
) -> Result<axum::response::Response, ProxyError> {
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, _status, body_bytes) =
        match read_decoded_body(response, ctx.tag, body_timeout).await {
            Ok(decoded) => decoded,
            Err(error) => {
                if let Some(decision) = http_recovery {
                    // A missing policy can hide a cancellation, pending result, or retry veto.
                    *decision = Some(RecoveryDecision::Ignore);
                }
                return Err(error);
            }
        };

    // 非 JSON 纯文本错误仍保留可读摘要；HTML 网关错误改成安全的上游说明，
    // 不把 Cloudflare 等网关的整页文档回显给 API 客户端。
    let parsed = parse_final_http_error_json(&body_bytes);
    if let Some(decision) = http_recovery {
        *decision = Some(classify_adapted_http_error(
            status,
            &response_headers,
            &body_bytes,
            parsed.as_ref().ok(),
        ));
    }
    let parsed_value: Value = match parsed {
        Ok(value) => value,
        Err(_) => {
            const MAX_RAW_ERROR_BYTES: usize = 1024;
            let lossy = String::from_utf8_lossy(&body_bytes);
            let text = upstream_html_error_message(status.as_u16(), Some(&lossy))
                .unwrap_or_else(|| lossy.into_owned());
            let truncated = if text.len() > MAX_RAW_ERROR_BYTES {
                let mut end = MAX_RAW_ERROR_BYTES;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…(truncated)", &text[..end])
            } else {
                text
            };
            log::warn!(
                "[Codex] Chat 错误响应不是合法 JSON，规整为错误摘要: body_bytes={} (content omitted)",
                body_bytes.len()
            );
            Value::String(truncated)
        }
    };

    let responses_error = transform_codex_chat::chat_error_to_response_error(Some(&parsed_value));

    strip_entity_headers_for_rebuilt_body(&mut response_headers);
    strip_hop_by_hop_response_headers(&mut response_headers);
    // Builder::header 是 append 语义；不先 remove 会和上游 Content-Type 双发。
    response_headers.remove(axum::http::header::CONTENT_TYPE);

    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }
    builder = builder.header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );

    let body = serde_json::to_vec(&responses_error).map_err(|e| {
        log::error!("[Codex] 序列化 Responses 错误体失败: {e}");
        ProxyError::TransformError(format!("Failed to serialize responses error: {e}"))
    })?;

    builder.body(axum::body::Body::from(body)).map_err(|e| {
        log::error!("[Codex] 构建 Responses 错误响应失败: {e}");
        ProxyError::Internal(format!("Failed to build response: {e}"))
    })
}

/// Recovery uses the complete decoded upstream evidence, never the adapter's
/// normalized client payload (which intentionally omits provider policy).
fn classify_adapted_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    parsed: Option<&Value>,
) -> RecoveryDecision {
    if body.len() > MAX_RECOVERY_BODY_BYTES
        || inspectable_recovery_body_length(headers, Some(body.len() as u64)).is_err()
    {
        return RecoveryDecision::Ignore;
    }
    const REASON: &str = "upstream_http_response_failed";
    match parsed {
        Some(payload) => {
            parsed_final_http_recovery_decision(status.as_u16(), payload, true, REASON)
        }
        None => unparsed_final_http_recovery_decision(
            status.as_u16(),
            body,
            response_declares_json(headers),
            false,
            REASON,
        ),
    }
}

/// 把转发层（非上游响应）的失败构造成富化的 Codex 错误响应。
///
/// 与 `handle_codex_chat_error_response`（处理上游真实错误响应、复制上游头）不同，
/// 这里没有上游响应可参照，只产出一个 `application/json` 错误体。状态码走
/// `map_proxy_error_to_status`，该函数已与 `ProxyError::into_response` 对齐。
///
/// 注意：`endpoint` 经 `endpoint_with_query` 可能携带 query（如 `?beta=true`）并被
/// 原样写入错误体。当前 Codex 端点不在 query 里放凭证，故安全；若将来复用到
/// query 携带密钥的端点（如 Gemini 的 `?key=`），需先脱敏再回显。
fn build_codex_proxy_error_response(
    ctx: &RequestContext,
    endpoint: &str,
    error: &ProxyError,
) -> Result<axum::response::Response, ProxyError> {
    let status = codex_proxy_error_status(endpoint, error);
    let image_result_unknown = codex_image_result_unknown(endpoint, error);
    let body = codex_proxy_error_json(&ctx.provider.name, &ctx.request_model, endpoint, error);
    let body = serde_json::to_vec(&body).map_err(|e| {
        log::error!("[Codex] 序列化代理错误体失败: {e}");
        ProxyError::Internal(format!("Failed to serialize proxy error: {e}"))
    })?;

    let mut builder = axum::response::Response::builder().status(status).header(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    if !image_result_unknown {
        if let Some(retry_after_secs) = error.retry_after_secs() {
            if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string()) {
                builder = builder.header(axum::http::header::RETRY_AFTER, value);
            }
        }
    }
    builder.body(axum::body::Body::from(body)).map_err(|e| {
        log::error!("[Codex] 构建代理错误响应失败: {e}");
        ProxyError::Internal(format!("Failed to build proxy error response: {e}"))
    })
}

fn codex_proxy_error_status(_endpoint: &str, error: &ProxyError) -> axum::http::StatusCode {
    if codex_response_result_unknown(error) {
        return axum::http::StatusCode::FAILED_DEPENDENCY;
    }
    axum::http::StatusCode::from_u16(map_proxy_error_to_status(error))
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
}

fn codex_image_result_unknown(endpoint: &str, error: &ProxyError) -> bool {
    codex_response_result_unknown(error) && codex_image_endpoint(endpoint)
}

fn codex_response_result_unknown(error: &ProxyError) -> bool {
    matches!(error, ProxyError::ResponsePending(_))
}

fn codex_image_endpoint(endpoint: &str) -> bool {
    let path = endpoint.split('?').next().unwrap_or(endpoint);
    path.ends_with("/images/generations") || path.ends_with("/images/edits")
}

fn codex_image_edit_endpoint(endpoint: &str) -> bool {
    endpoint.split('?').next() == Some("/v1/images/edits")
}

fn codex_proxy_error_json(
    provider_name: &str,
    request_model: &str,
    endpoint: &str,
    error: &ProxyError,
) -> Value {
    let result_unknown = codex_response_result_unknown(error);
    let image_result_unknown = result_unknown && codex_image_endpoint(endpoint);
    let (mut body, upstream_status, upstream_period_limit) = match error {
        ProxyError::UpstreamError { status, body } => {
            let parsed_body = body.as_deref().map(terminal_error_payload);
            let mut projected =
                transform_codex_chat::chat_error_to_response_error(parsed_body.as_ref());
            let upstream_period_limit = parsed_body
                .as_ref()
                .filter(|_| {
                    matches!(
                        endpoint.split('?').next(),
                        Some("/responses" | "/v1/responses")
                    )
                })
                .map(|payload| {
                    let period_limit = deferred_usage_limit_period("error", payload).is_some();
                    let projected_error = &mut projected["error"];
                    if period_limit
                        && projected_error["type"] == "upstream_error"
                        && (projected_error["code"].is_null()
                            || projected_error["code"] == "usage_limit_reached")
                    {
                        // Desktop may only receive the HTTP envelope and this projected body.
                        projected_error["type"] = json!("usage_limit_reached");
                        projected_error["code"] = json!("usage_limit_reached");
                    }
                    if let Some(retryable) = explicit_retry_decision(payload) {
                        projected_error["retryable"] = Value::Bool(retryable);
                    }
                    period_limit
                });
            (projected, Some(*status), upstream_period_limit)
        }
        _ => (
            json!({
                "error": {
                    "message": get_error_message(error),
                    "type": "proxy_error",
                    "code": if image_result_unknown {
                        "cc_switch_image_result_unknown"
                    } else if result_unknown {
                        "cc_switch_response_result_unknown"
                    } else {
                        codex_proxy_error_code(error)
                    },
                    "param": Value::Null,
                }
            }),
            None,
            None,
        ),
    };

    let Some(error_obj) = body
        .get_mut("error")
        .and_then(|value| value.as_object_mut())
    else {
        return body;
    };

    let actionable_upstream_message = match error {
        ProxyError::UpstreamError { status, body } => {
            actionable_upstream_error_message(*status, body.as_deref())
        }
        _ => None,
    };

    let message = if upstream_status == Some(413) {
        // 413 来自上游渠道商的网关（典型是 nginx 的 client_max_body_size），不是 CC
        // Switch 本地代理的限制（本地 DefaultBodyLimit 已放到 200MB）。上游响应体往往是
        // 一整段 nginx HTML，对用户毫无价值，这里替换成明确指向上游 + 可操作的指引，
        // 避免「以为是 CC Switch 封装了 nginx / 是本地代理的锅」这种反复出现的误解。
        format!(
            concat!(
                "Upstream provider rejected the request with HTTP 413 (Payload Too Large). ",
                "The request body exceeds the upstream gateway's size limit; this is the ",
                "provider's server-side limit, not a CC Switch limit. ",
                "Provider: {provider}; model: {model}; endpoint: {endpoint}. ",
                "To recover, shrink the request: run /compact, remove large pasted logs or ",
                "inline images, or ask the provider to raise its request body limit ",
                "(e.g. nginx client_max_body_size)."
            ),
            provider = provider_name,
            model = request_model,
            endpoint = endpoint,
        )
    } else if let Some(guidance) = actionable_upstream_message {
        format!(
            "{guidance} Provider: {provider_name}; model: {request_model}; endpoint: {endpoint}."
        )
    } else {
        let cause = error_obj
            .get("message")
            .and_then(|value| value.as_str())
            .map(ToString::to_string)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| get_error_message(error));
        let status_fragment = upstream_status
            .map(|status| format!("; upstream_status: HTTP {status}"))
            .unwrap_or_default();
        if image_result_unknown {
            format!(
                "The OpenAI image request was sent, but the connection closed before a final result was received. Provider: {provider_name}; model: {request_model}; endpoint: {endpoint}; cause: {cause}. The result state is unknown and this request must not be replayed automatically."
            )
        } else if result_unknown {
            format!(
                "The upstream request entered the send phase, but the connection closed before a final response was received. Provider: {provider_name}; model: {request_model}; endpoint: {endpoint}; cause: {cause}. This is not a rate limit. The result state is unknown and this request must not be replayed automatically."
            )
        } else if matches!(error, ProxyError::ForwardFailed(_)) {
            let failure = if provider_name.eq_ignore_ascii_case("OpenAI Official") {
                "OpenAI Codex upstream connection failed"
            } else {
                "Upstream provider connection failed"
            };
            format!(
                "{failure} while sending Codex endpoint {endpoint}. Provider: {provider_name}; model: {request_model}; cause: {cause}"
            )
        } else {
            format!(
                "CC Switch local proxy failed while handling Codex endpoint {endpoint}. Provider: {provider_name}; model: {request_model}{status_fragment}; cause: {cause}"
            )
        }
    };

    error_obj.insert(
        "message".to_string(),
        Value::String(compact_error_message(&message, 1800)),
    );

    if error_obj
        .get("type")
        .and_then(|value| value.as_str())
        .map(|value| value.trim().is_empty())
        .unwrap_or(true)
    {
        error_obj.insert("type".to_string(), Value::String("proxy_error".to_string()));
    }

    if result_unknown {
        error_obj.insert(
            "code".to_string(),
            Value::String(
                if image_result_unknown {
                    "cc_switch_image_result_unknown"
                } else {
                    "cc_switch_response_result_unknown"
                }
                .to_string(),
            ),
        );
        error_obj.insert("retryable".to_string(), Value::Bool(false));
    } else if error_obj.get("code").map(Value::is_null).unwrap_or(true) {
        error_obj.insert(
            "code".to_string(),
            Value::String(codex_proxy_error_code(error).to_string()),
        );
    }

    error.apply_local_transport_error_metadata(error_obj);

    if !error_obj.contains_key("param") {
        error_obj.insert("param".to_string(), Value::Null);
    }

    error_obj.insert(
        "provider".to_string(),
        Value::String(provider_name.to_string()),
    );
    error_obj.insert(
        "model".to_string(),
        Value::String(request_model.to_string()),
    );
    // 仅用于 Codex 本地路由；不要复用到 query 可能携带凭证的端点。
    error_obj.insert("endpoint".to_string(), Value::String(endpoint.to_string()));
    if let Some(status) = upstream_status {
        error_obj.insert(
            "upstream_status".to_string(),
            Value::Number(serde_json::Number::from(status)),
        );
    }

    // The projected error retains only selected provider fields. If a hidden
    // terminal conflict was lost in that projection, keep the refusal on the
    // wire so Desktop cannot register the error as a resumable period limit.
    if upstream_period_limit == Some(false) && deferred_usage_limit_period("error", &body).is_some()
    {
        body["error"]["retryable"] = Value::Bool(false);
    }

    body
}

fn codex_proxy_error_code(error: &ProxyError) -> &'static str {
    match error {
        ProxyError::ForwardFailed(_) => super::error::CCSM_UPSTREAM_TRANSPORT_ERROR_CODE,
        ProxyError::Timeout(_) | ProxyError::StreamIdleTimeout(_) => "cc_switch_timeout",
        ProxyError::ResponsePending(_) => "cc_switch_response_pending",
        ProxyError::RequestHealthBlocked(_) => "cc_switch_request_health_blocked",
        ProxyError::NoAvailableProvider => "cc_switch_no_available_provider",
        ProxyError::AllProvidersCircuitOpen => "cc_switch_all_providers_circuit_open",
        ProxyError::AdmissionQueueTimeout { .. } => "cc_switch_admission_queue_timeout",
        ProxyError::NoProvidersConfigured => "cc_switch_no_providers_configured",
        ProxyError::MaxRetriesExceeded => "cc_switch_max_retries_exceeded",
        ProxyError::ProviderUnhealthy(_) => "cc_switch_provider_unhealthy",
        ProxyError::ConfigError(_) => "cc_switch_config_error",
        ProxyError::TransformError(_) => "cc_switch_transform_error",
        ProxyError::InvalidRequest(_) => "cc_switch_invalid_request",
        ProxyError::AuthError(_) => "cc_switch_auth_error",
        ProxyError::UpstreamError { .. } => "cc_switch_upstream_error",
        ProxyError::DatabaseError(_) => "cc_switch_database_error",
        ProxyError::Internal(_) => "cc_switch_internal_error",
        ProxyError::AlreadyRunning
        | ProxyError::NotRunning
        | ProxyError::BindFailed(_)
        | ProxyError::StopTimeout
        | ProxyError::StopFailed(_)
        | ProxyError::ResponseBodyTooLarge(_) => "cc_switch_proxy_error",
    }
}

fn compact_error_message(message: &str, max_chars: usize) -> String {
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }

    let truncated = normalized
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim_end()
        .to_string();
    format!("{truncated}…(truncated)")
}

// ============================================================================
// Gemini API 处理器
// ============================================================================

/// 处理 Gemini API 请求（透传，包括查询参数）
pub async fn handle_gemini(
    State(state): State<ProxyState>,
    uri: axum::http::Uri,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let method = parts.method.clone();
    let headers = parts.headers;
    let mut extensions = parts.extensions;
    let body_bytes = collect_request_body(req_body).await?;
    extensions.insert(super::forwarder::ClientRequestBodyBytes(body_bytes.len()));
    // GET 类只读端点（/v1beta/models、/v1beta/models/<model> 等）没有请求体，
    // 不能强制 parse 为 JSON —— 否则空 body 会被拒绝。
    let body: Value = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?
    };

    // Gemini 的模型名称在 URI 中
    let mut ctx = RequestContext::new(&state, &body, &headers, AppType::Gemini, "Gemini", "gemini")
        .await?
        .with_model_from_uri(&uri);

    // 提取完整的路径和查询参数
    let endpoint = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let forwarder = ctx.create_forwarder(&state);
    let mut result = match forwarder
        .forward_with_retry(
            &AppType::Gemini,
            method,
            endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            update_context_provider_for_forward_error(&state, &mut ctx, err.provider.take());
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    let connection_guard = result.connection_guard.take();
    ctx.outbound_model = result.outbound_model.take();
    ctx.provider = result.provider;
    let response = result.response;

    process_response(
        response,
        &ctx,
        &state,
        &GEMINI_PARSER_CONFIG,
        connection_guard,
    )
    .await
}

fn should_use_claude_transform_streaming(
    requested_streaming: bool,
    upstream_is_sse: bool,
    api_format: &str,
    is_codex_oauth: bool,
) -> bool {
    requested_streaming || upstream_is_sse || (is_codex_oauth && api_format == "openai_responses")
}

async fn responses_sse_stream_to_anthropic_message(
    stream: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    hosted_web_search_name: Option<String>,
    max_web_search_uses: Option<u64>,
    body_timeout: std::time::Duration,
) -> Result<Value, ProxyError> {
    let events =
        super::providers::streaming_responses::create_anthropic_event_stream_from_responses(
            stream,
            hosted_web_search_name,
            max_web_search_uses,
            MAX_RESPONSE_BODY_BYTES,
        );
    let collect = collect_anthropic_message_with_limit(events, MAX_RESPONSE_BODY_BYTES);
    if body_timeout.is_zero() {
        collect.await
    } else {
        tokio::time::timeout(body_timeout, collect)
            .await
            .map_err(|_| {
                ProxyError::Timeout(format!(
                    "响应体读取超时: {}s（上游发完响应头后 body 未到达）",
                    body_timeout.as_secs()
                ))
            })?
    }
}

async fn collect_anthropic_message_with_limit(
    events: impl futures::Stream<
        Item = Result<super::providers::streaming_responses::AnthropicStreamEvent, ProxyError>,
    >,
    limit: usize,
) -> Result<Value, ProxyError> {
    tokio::pin!(events);
    let mut encoded_size = 0;
    let mut message = transform_codex_anthropic::AnthropicMessageAccumulator::default();
    while let Some(event) = events.next().await {
        message.push_event(event?.into_budgeted_payload(&mut encoded_size, limit)?)?;
    }
    message.finish()
}

/// 把 OpenAI Responses SSE 流聚合成一个完整的 Responses JSON 对象，供下游转成 Anthropic
/// 非流响应。仅在 Codex OAuth 把 `stream:false` 强制升级为 SSE 的场景下调用。
///
/// 复用 `proxy::sse` 的 `SseBlocks`/`strip_sse_field`：`SseBlocks` 同时支持
/// `\n\n` 与 `\r\n\r\n` 两种分隔符，`strip_sse_field` 兼容带/不带空格的字段写法。
pub(crate) fn responses_sse_to_response_value(body: &str) -> Result<Value, ProxyError> {
    let mut blocks = SseBlocks::new(body.trim_start_matches('\u{feff}'));
    let mut completed_response: Option<Value> = None;
    let mut output_items = Vec::new();
    let mut output_text_deltas = Vec::new();

    // strict=false 用于残余尾块：截断的半截 JSON 忽略而非报错，避免破坏
    // 已聚合好的完整响应（codex_oauth 聚合路径也复用本函数）
    let mut process_block = |block: &str, strict: bool| -> Result<(), ProxyError> {
        // 残余尾块（strict=false）在已拿到 completed 后整体跳过——codex_oauth 聚合
        // 路径也复用本函数，已完成后再执行残余里的完整 response.failed/杂事件会把
        // 成功响应翻成 422（C8）。
        if !strict && completed_response.is_some() {
            return Ok(());
        }
        let mut event_name = "";
        let mut data_lines: Vec<&str> = Vec::new();

        for line in block.lines() {
            let line = line.trim_start();
            if let Some(evt) = strip_sse_field(line, "event") {
                event_name = evt.trim();
            } else if let Some(d) = strip_sse_field(line, "data") {
                data_lines.push(d);
            }
        }

        if data_lines.is_empty() {
            return Ok(());
        }

        let data_str = data_lines.join("\n");
        if data_str.trim() == "[DONE]" {
            return Ok(());
        }

        let data: Value = match serde_json::from_str(&data_str) {
            Ok(v) => v,
            Err(_) if !strict => return Ok(()),
            Err(e) => {
                return Err(ProxyError::TransformError(format!(
                    "Failed to parse upstream SSE event: {e}"
                )))
            }
        };

        let event_name = if event_name.is_empty() {
            data.get("type").and_then(Value::as_str).unwrap_or("")
        } else {
            event_name
        };

        match event_name {
            "response.output_text.delta" => {
                if let Some(delta) = data.get("delta").and_then(|value| value.as_str()) {
                    output_text_deltas.push(delta.to_string());
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    output_items.push(item.clone());
                }
            }
            "response.completed" => {
                completed_response = Some(data.get("response").cloned().unwrap_or(data));
            }
            "response.failed" => {
                let message = data
                    .pointer("/response/error/message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("response.failed event received");
                return Err(ProxyError::TransformError(message.to_string()));
            }
            _ => {}
        }
        Ok(())
    };

    for block in blocks.by_ref() {
        process_block(block, true)?;
    }
    // 最后一个事件后可能没有空行分隔（错标 SSE 兜底/非规范上游常见）：
    // 残余 buffer 当最后一块处理，否则尾部的 response.completed 会被丢掉。
    // 已完成时的跳过判定在闭包内（C8）。
    process_block(blocks.remaining(), false)?;

    let mut response = completed_response.ok_or_else(|| {
        ProxyError::TransformError("No response.completed event in upstream SSE".to_string())
    })?;

    let has_message_item = output_items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("message"));
    if !has_message_item && !output_text_deltas.is_empty() {
        // Codex OAuth 的文本流可能只发送 output_text.delta，不发送完整 output_item.done。
        // 非流式聚合时需要把 delta 合成 Responses output message，供下游 Chat 转换器读取。
        output_items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": output_text_deltas.join("")
            }]
        }));
    }

    if !output_items.is_empty() {
        if let Some(obj) = response.as_object_mut() {
            obj.insert("output".to_string(), Value::Array(output_items));
        } else {
            return Err(ProxyError::TransformError(
                "response.completed payload is not an object".to_string(),
            ));
        }
    }

    Ok(response)
}

/// 判断响应体是否"看起来像" SSE 文本（#2234 兜底嗅探）。
///
/// 仅在 JSON 解析已失败后调用：合法 JSON 不可能以这些前缀开头，误判面为零。
/// 覆盖 SSE 规范的全部四种字段行；包含 ":" 是因为 OpenRouter 等会在流前发
/// `: PROCESSING` 注释行。
fn body_looks_like_sse(body: &str) -> bool {
    let trimmed = body.trim_start_matches('\u{feff}').trim_start();
    SSE_FIELD_PREFIXES
        .iter()
        .any(|prefix| trimmed.as_bytes().starts_with(prefix))
}

/// 构造带现场诊断的上游解析错误：只附结构化分类与元数据，
/// 避免响应正文经错误链间接进入持久化日志。
fn upstream_body_parse_error(
    prefix: &str,
    err: &serde_json::Error,
    headers: &axum::http::HeaderMap,
    body: &str,
) -> ProxyError {
    ProxyError::TransformError(format!(
        "{prefix}: {err} {}",
        body_diagnostics_suffix(headers, body)
    ))
}

/// SSE 聚合兜底失败时，给聚合器内部错误附加同款现场诊断，
/// 使命中 #2234 嗅探臂的客户端也拿到根因线索，
/// 而非仅 "No chat completion choices in upstream SSE" 这类无 header/body 的裸消息。
fn aggregate_fallback_error(
    err: ProxyError,
    headers: &axum::http::HeaderMap,
    body: &str,
) -> ProxyError {
    let base = match &err {
        ProxyError::TransformError(m) => m.clone(),
        other => other.to_string(),
    };
    ProxyError::TransformError(format!("{base} {}", body_diagnostics_suffix(headers, body)))
}

/// 将正文归入有限类别，保留 HTML/SSE/乱码等关键线索而不记录正文。
fn classify_body_for_diagnostics(body: &str) -> &'static str {
    let trimmed = body.trim_start_matches('\u{feff}').trim_start();
    if trimmed.is_empty() {
        return "empty";
    }
    if body_looks_like_sse(trimmed) {
        return "sse";
    }

    // 分类只检查前 4 KiB，避免为了诊断再次线性扫描异常返回的超大正文。
    let sample = trimmed.chars().take(4096).collect::<String>();
    let prefix = sample
        .chars()
        .take(256)
        .collect::<String>()
        .to_ascii_lowercase();
    if ["<!doctype html", "<html", "<head", "<body"]
        .iter()
        .any(|marker| prefix.starts_with(marker))
    {
        return "html";
    }
    if sample.contains('\u{fffd}')
        || sample
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return "binary-or-encoded";
    }
    if prefix.starts_with('{') || prefix.starts_with('[') {
        return "json-like";
    }
    "text"
}

/// 现场诊断后缀：content-type、content-encoding、body 长度与安全分类，不含正文。
fn body_diagnostics_suffix(headers: &axum::http::HeaderMap, body: &str) -> String {
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<none>")
    };
    format!(
        "(content-type: {}; content-encoding: {}; body-bytes: {}; body-kind: {}; content omitted)",
        header_str("content-type"),
        header_str("content-encoding"),
        body.len(),
        classify_body_for_diagnostics(body),
    )
}

/// 从 SSE chunk 的 error 字段提取可报告的错误消息。占位形状（空对象、空消息、
/// false、空字符串等，常见于 OpenAI 兼容网关每 chunk 附带的 error 字段）返回
/// None——不应据此判定整条流失败（否则会把成功流误杀成 422，C12/C2234 目标人群）。
fn error_event_message(error: &Value) -> Option<String> {
    if let Some(msg) = error.get("message").and_then(|m| m.as_str()) {
        return (!msg.is_empty()).then(|| msg.to_string());
    }
    if let Some(s) = error.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    None
}

/// 解析单个 SSE 块的 event 名与 data 负载（多行 data 按规范以 \n 连接）。
/// 行首允许前导空白后再匹配字段名——与 body_looks_like_sse 的 trim 宽容度对齐，
/// 否则缩进的 `  data:` 行被嗅探接受却在此静默丢失（C4）。返回 None 表示无 data 行。
fn sse_block_parts(block: &str) -> Option<(String, String)> {
    let mut event_name = String::new();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in block.lines() {
        let line = line.trim_start();
        if let Some(evt) = strip_sse_field(line, "event") {
            event_name = evt.trim().to_string();
        } else if let Some(d) = strip_sse_field(line, "data") {
            data_lines.push(d);
        }
    }
    (!data_lines.is_empty()).then(|| (event_name, data_lines.join("\n")))
}

/// 把 Chat Completions 流式 SSE 聚合为单个 chat.completion JSON（#2234 兜底）。
///
/// 专供非流式分支使用：上游对 stream:false 返回了 SSE 体但 Content-Type 没标
/// text/event-stream，header 检查（is_sse）失效。聚合后喂给既有非流转换器
/// （Claude 侧 openai_to_anthropic、Codex 侧 chat_completion_to_response_with_context），
/// 客户端拿到的仍是合法 JSON，非流语义不变。
/// 增量合并语义与 providers/streaming.rs 对齐：tool_calls 按 delta.index 定位，
/// id/name 出现即覆盖、arguments 字符串拼接；reasoning 各形态（reasoning_content /
/// reasoning / reasoning_details）经 codex_chat_common 公共提取器并入同一累加器；
/// finish_reason 首个非 null 即锁定（kimi-k2.6 会在 tool_use 后再发带
/// finish_reason 的尾块，见 streaming.rs）。
fn chat_sse_to_response_value(body: &str) -> Result<Value, ProxyError> {
    // 剥 BOM：嗅探器接受 BOM 开头，但 strip_sse_field 按行首精确匹配，
    // 不剥会让首个 data 行静默丢失
    let mut blocks = SseBlocks::new(body.trim_start_matches('\u{feff}'));

    let mut id = Value::Null;
    let mut created = Value::Null;
    let mut model = Value::Null;
    let mut content = String::new();
    let mut reasoning_content = String::new();
    // tool_calls 以 BTreeMap 按 index 聚合：上游可控的 index（u64）不会 densify
    // 数组——旧的 `while len() <= index { push }` 写法遇到 index=4e9 会 OOM 整个
    // 进程（C1）。BTreeMap 既免去无界分配，又天然保持 index 有序输出。
    let mut tool_calls: std::collections::BTreeMap<usize, Value> =
        std::collections::BTreeMap::new();
    let mut finish_reason = Value::Null;
    let mut usage = Value::Null;
    let mut saw_choice = false;

    // strict=false 用于残余尾块：截断的半截 JSON 忽略而非报错，与
    // responses_sse_to_response_value 的残余处理对称（C2），否则一个被掐断的
    // 尾块会把已聚合完整的响应误杀成 422。
    let mut process_event =
        |event_name: &str, data_str: &str, strict: bool| -> Result<(), ProxyError> {
            let trimmed = data_str.trim();
            if trimmed == "[DONE]" {
                return Ok(());
            }
            if trimmed.is_empty() {
                return Ok(());
            }
            let chunk: Value = match serde_json::from_str(data_str) {
                Ok(v) => v,
                Err(_) if !strict => return Ok(()),
                Err(e) => {
                    return Err(ProxyError::TransformError(format!(
                        "Failed to parse upstream SSE chunk: {e}"
                    )))
                }
            };

            // `event: error` 事件：错误由事件名标记，data 体未必有 error 键（直接是
            // 错误对象）。即便此前已聚合完整 choice 也要据此判失败，否则会把网关的
            // 配额/限流错误伪装成成功（C18）。
            if event_name.eq_ignore_ascii_case("error") {
                let message = chunk
                    .get("error")
                    .and_then(error_event_message)
                    .or_else(|| error_event_message(&chunk))
                    .unwrap_or_else(|| "upstream error event in SSE stream".to_string());
                return Err(ProxyError::TransformError(message));
            }
            // 网关把错误作为普通 data chunk 下发（{"error":{...}}）：仅在 error 含
            // 可报告消息时判失败。空对象 / 空消息 / null / false 等占位形状（部分
            // OpenAI 兼容网关每 chunk 都带）不能据此误杀成功流（C12）。
            if let Some(message) = chunk
                .get("error")
                .filter(|e| !e.is_null())
                .and_then(error_event_message)
            {
                return Err(ProxyError::TransformError(message));
            }

            // 首个"有意义"的值锁定 envelope。Azure 的 content-filter 前置块带
            // ""/0 占位（streaming.rs 有同款空串守卫），不能让占位值冻结字段
            for (slot, key) in [
                (&mut id, "id"),
                (&mut created, "created"),
                (&mut model, "model"),
            ] {
                if slot.is_null() {
                    if let Some(v) = chunk.get(key).filter(|v| envelope_value_meaningful(v)) {
                        *slot = v.clone();
                    }
                }
            }
            // OpenAI 语义：usage 只在最终 chunk 非 null
            if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
                usage = u.clone();
            }

            // 代理上下文只存在单选择（n=1），仅聚合 index==0 的 choice
            let Some(choice) = chunk
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|ch| ch.get("index").and_then(|i| i.as_u64()).unwrap_or(0) == 0)
                })
            else {
                return Ok(());
            };

            // "见过响应"的证据必须是 choice payload：metadata/usage-only chunk +
            // [DONE] 的流（全程无 choice）若也算数，会绕过下方两道守卫、
            // 包装出空内容假成功
            saw_choice = true;

            // finish_reason 首个非 null 即锁定（对齐 streaming.rs 的 first-wins：
            // 多 finish_reason 上游的尾块 "stop" 不能覆盖先到的 "tool_calls"）
            if finish_reason.is_null() {
                if let Some(fr) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                    finish_reason = fr.clone();
                }
            }
            // payload 选择：正常增量走 delta；但假流式中转会把完整 chat.completion
            // 包成单事件（message 而非 delta），有的还附带空 delta:{}。delta 为空对象
            // 且存在 message 时改用 message 快照（覆盖此前累计的增量，防混合形态双计），
            // 否则内容被静默丢弃、完成性守卫又被其 finish_reason 击穿 → 空内容假成功（C3）。
            let delta_nonempty = choice
                .get("delta")
                .and_then(|d| d.as_object())
                .is_some_and(|o| !o.is_empty());
            let (payload, is_full_message) = if delta_nonempty {
                (choice.get("delta").unwrap(), false)
            } else if let Some(message) = choice.get("message") {
                (message, true)
            } else if let Some(delta) = choice.get("delta") {
                // 空 delta 且无 message：正常的纯 finish_reason 收尾块
                (delta, false)
            } else {
                return Ok(());
            };
            if is_full_message {
                content.clear();
                reasoning_content.clear();
                tool_calls.clear();
            }
            match payload.get("content") {
                Some(Value::String(text)) => content.push_str(text),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                            content.push_str(text);
                        } else if let Some(refusal) = part.get("refusal").and_then(|r| r.as_str()) {
                            content.push_str(refusal);
                        }
                    }
                }
                _ => {}
            }
            // refusal：OpenAI 官方拒绝形态（delta.refusal / message.refusal 字符串）。
            // 两个下游转换器都把 refusal 当可见内容，漏读会让拒绝响应变空消息假成功（C15）。
            if let Some(refusal) = payload.get("refusal").and_then(|r| r.as_str()) {
                content.push_str(refusal);
            }
            // reasoning 字段穷举提取直接复用 codex_chat_common（reasoning_content >
            // reasoning 字符串/对象 > reasoning_details），避免第三份手写实现漏档：
            // MiMo/OpenRouter 等只发 reasoning_details 的 provider 否则会丢思考内容
            if let Some(text) = extract_reasoning_field_text(payload) {
                reasoning_content.push_str(&text);
            }
            if let Some(deltas) = payload.get("tool_calls").and_then(|t| t.as_array()) {
                for (pos, tc) in deltas.iter().enumerate() {
                    merge_tool_call_delta(&mut tool_calls, tc, pos);
                }
            } else if let Some(fc) = payload.get("function_call").filter(|v| !v.is_null()) {
                // legacy function_call（2023 弃用但仍有中转回传）→ 当单个 tool_call。
                // 两个下游转换器都支持 function_call，漏读会让 finish_reason
                // "function_call"→stop_reason "tool_use" 却零工具块、卡死 agent 循环（C17）。
                let synthetic = json!({
                    "index": 0,
                    "id": fc.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    "type": "function",
                    "function": fc,
                });
                merge_tool_call_delta(&mut tool_calls, &synthetic, 0);
            }
            Ok(())
        };

    for block in blocks.by_ref() {
        if let Some((event, data)) = sse_block_parts(block) {
            process_event(&event, &data, true)?;
        }
    }
    // 最后一个事件后可能没有空行分隔（半截流/非规范上游）：残余 buffer 当最后一块
    // 处理，strict=false 容忍被掐断的尾块（C2）。
    if let Some((event, data)) = sse_block_parts(blocks.remaining()) {
        process_event(&event, &data, false)?;
    }

    if !saw_choice {
        return Err(ProxyError::TransformError(
            "No chat completion choices in upstream SSE".to_string(),
        ));
    }
    // [DONE] 只结束 SSE 传输，不能替代模型的 finish_reason。缺失语义终态时
    // 一律按截断处理，避免把半截内容包装成成功响应。
    if finish_reason.is_null() {
        return Err(ProxyError::TransformError(
            "Upstream SSE stream appears truncated (no finish_reason)".to_string(),
        ));
    }

    // tool_calls 终结化：全空壳（index 空洞或未收到任何字段）直接丢弃（避免幽灵
    // tool_use）；缺 id/name 的按原始 index 回填合成值（对齐 streaming.rs 的
    // tool_call_{idx}/unknown_tool）——空 id 会破坏 Claude 的 tool_use_id ↔
    // tool_result 回程
    let tool_calls: Vec<Value> = tool_calls
        .into_iter()
        .filter(|(_, tc)| {
            tc["id"].as_str().is_some_and(|s| !s.is_empty())
                || tc["function"]["name"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                || tc["function"]["arguments"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
        })
        .map(|(index, mut tc)| {
            if tc["id"].as_str().is_none_or(str::is_empty) {
                tc["id"] = json!(format!("tool_call_{index}"));
            }
            if tc["function"]["name"].as_str().is_none_or(str::is_empty) {
                tc["function"]["name"] = json!("unknown_tool");
            }
            tc
        })
        .collect();

    let mut message = serde_json::Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert("content".to_string(), json!(content));
    if !reasoning_content.is_empty() {
        message.insert("reasoning_content".to_string(), json!(reasoning_content));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".to_string(), Value::Array(tool_calls));
    }

    // 上游未回传有效 id 时合成 UUID：留 null/"" 会让下游 dedup_request_id 退化为
    // 常量 "session:" 全局碰撞，INSERT OR REPLACE 静默覆盖前序 usage 行、少计成本（C9）。
    let id = if envelope_value_meaningful(&id) {
        id
    } else {
        json!(uuid::Uuid::new_v4().to_string())
    };

    let mut response = json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
        }],
    });
    if !usage.is_null() {
        response["usage"] = usage;
    }
    Ok(response)
}

/// envelope 字段是否"有意义"：过滤 null、空串与数值 0（含浮点 0.0——Azure
/// content-filter 前置块的占位值），避免占位值抢先冻结 id/model/created。
fn envelope_value_meaningful(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

/// 合并单条 tool_calls 增量到按 index 聚合的 BTreeMap：OpenAI 流式把 id/name 放
/// 首个增量、arguments 分片下发，按 delta.index 定位目标；缺 index 时退到所在数组
/// 中的位置（message 形态的完整 tool_calls 常不带 index，按 0 会互相覆盖）。
fn merge_tool_call_delta(
    tool_calls: &mut std::collections::BTreeMap<usize, Value>,
    delta: &Value,
    fallback_index: usize,
) {
    let index = delta
        .get("index")
        .and_then(|i| i.as_u64())
        .map(|i| i as usize)
        .unwrap_or(fallback_index);
    let target = tool_calls.entry(index).or_insert_with(|| {
        json!({
            "id": "",
            "type": "function",
            "function": {"name": "", "arguments": ""}
        })
    });
    if let Some(v) = delta
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        target["id"] = json!(v);
    }
    if let Some(func) = delta.get("function") {
        if let Some(name) = func
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            target["function"]["name"] = json!(name);
        }
        // arguments：string 直接拼接；object/array 序列化后拼接——非流 message
        // 快照常把 arguments 作对象回传（OpenAI 兼容偏差），只认 string 会丢参数
        // 致工具空输入执行（C16）
        match func.get("arguments") {
            Some(Value::String(args)) => {
                if let Some(existing) = target["function"]["arguments"].as_str() {
                    target["function"]["arguments"] = json!(format!("{existing}{args}"));
                }
            }
            Some(v @ (Value::Object(_) | Value::Array(_))) => {
                let serialized = serde_json::to_string(v).unwrap_or_default();
                if let Some(existing) = target["function"]["arguments"].as_str() {
                    target["function"]["arguments"] = json!(format!("{existing}{serialized}"));
                }
            }
            _ => {}
        }
    }
}

// ============================================================================
// 使用量记录（保留用于 Claude 转换逻辑）
// ============================================================================

/// 将 forwarder 返回的失败 provider 修正为本次请求真正命中的 route provider。
///
/// 参数:
/// - `state`: 代理共享状态，用于读取 route 引用的目标 provider。
/// - `ctx`: 当前请求上下文，会被原地更新。
/// - `reported_provider`: forwarder 错误携带的 provider；旧路径可能仍是外层 MultiRouter。
///
/// 副作用:
/// - 只修改 `ctx.provider`，不会写数据库或用户配置。
fn update_context_provider_for_forward_error(
    state: &ProxyState,
    ctx: &mut RequestContext,
    reported_provider: Option<crate::provider::Provider>,
) {
    if let Some(provider) = reported_provider {
        ctx.provider = provider;
    }
    ctx.provider = resolve_forward_error_provider_for_logging(
        state,
        &ctx.app_type,
        ctx.app_type_str,
        &ctx.request_model,
        &ctx.provider,
    );
}

/// 为失败日志和错误响应推断更准确的 effective provider。
///
/// Codex MultiRouter 的 `forward()` 会在内部解析 route；成功路径会把 effective
/// provider 带回调用方，但失败路径历史上只留下外层 router，导致 UI 里 502 显示为
/// “OpenAI Multi-Model Router” 而不是 `router::route::<id>`。这里复用同一套
/// route 解析和 target materialize 逻辑，在落库前补回可诊断的真实 route 身份。
fn resolve_forward_error_provider_for_logging(
    state: &ProxyState,
    app_type: &AppType,
    app_type_str: &str,
    request_model: &str,
    provider: &crate::provider::Provider,
) -> crate::provider::Provider {
    if !matches!(app_type, AppType::Codex)
        || provider
            .settings_config
            .get("codexRouting")
            .or_else(|| provider.settings_config.get("codexModelRoutes"))
            .or_else(|| provider.settings_config.get("modelRoutes"))
            .is_none()
    {
        return provider.clone();
    }

    let Some(route_provider) = resolve_forward_error_route_provider(provider, request_model) else {
        return provider.clone();
    };

    let Some(target_provider_id) =
        super::providers::codex_route_target_provider_id(&route_provider)
    else {
        return route_provider;
    };

    match state
        .provider_router
        .get_provider_by_id(target_provider_id, app_type_str)
    {
        Ok(Some(target_provider)) => {
            super::providers::materialize_codex_routed_provider_from_target(
                &route_provider,
                &target_provider,
            )
        }
        Ok(None) => {
            log::warn!(
                "[codex] MultiRouter route {} 引用了不存在的目标 provider {}，失败日志保留 route 身份",
                route_provider.name,
                target_provider_id
            );
            route_provider
        }
        Err(err) => {
            log::warn!(
                "[codex] 读取 MultiRouter route 目标 provider {} 失败，失败日志保留 route 身份: {}",
                target_provider_id,
                err
            );
            route_provider
        }
    }
}

fn resolve_forward_error_route_provider(
    provider: &crate::provider::Provider,
    request_model: &str,
) -> Option<crate::provider::Provider> {
    let probe_body = if request_model.is_empty() || request_model.eq_ignore_ascii_case("unknown") {
        json!({})
    } else {
        json!({ "model": request_model })
    };
    if probe_body.get("model").is_some() {
        super::providers::resolve_codex_model_routed_provider(provider, &probe_body)
    } else {
        super::forwarder::resolve_codex_raw_passthrough_route_provider(provider, &probe_body)
    }
}

fn log_forward_error(
    state: &ProxyState,
    ctx: &RequestContext,
    is_streaming: bool,
    error: &ProxyError,
) {
    use super::usage::logger::UsageLogger;

    let logger = UsageLogger::new(&state.db);
    let status_code = map_proxy_error_to_status(error);
    let error_message = get_error_message(error);
    let request_id = uuid::Uuid::new_v4().to_string();

    if let Err(e) = logger.log_error_with_context(
        request_id,
        ctx.provider.id.clone(),
        ctx.app_type_str.to_string(),
        ctx.request_model.clone(),
        status_code,
        error_message,
        ctx.latency_ms(),
        is_streaming,
        Some(ctx.session_id.clone()),
        None,
    ) {
        log::warn!("记录失败请求日志失败: {e}");
    }
}

/// 记录请求使用量
///
/// `outbound_model` 是「按请求计价」模式的锚点：实际发往上游的模型
/// （路由接管映射后的真值，无映射时等于 request_model）。
#[allow(clippy::too_many_arguments)]
async fn log_usage(
    state: &ProxyState,
    provider_id: &str,
    app_type: &str,
    model: &str,
    request_model: &str,
    outbound_model: &str,
    usage: TokenUsage,
    latency_ms: u64,
    first_token_ms: Option<u64>,
    is_streaming: bool,
    status_code: u16,
    session_id: Option<String>,
) {
    use super::usage::logger::UsageLogger;

    if !usage_logging_enabled(state) {
        return;
    }

    let logger = UsageLogger::new(&state.db);

    let (multiplier, pricing_model_source) =
        logger.resolve_pricing_config(provider_id, app_type).await;
    let pricing_model = if pricing_model_source == PRICING_SOURCE_REQUEST {
        outbound_model
    } else {
        model
    };

    let dedup_scope = super::usage::parser::dedup_scope_for_app(app_type, provider_id);
    let request_id = usage.dedup_request_id(dedup_scope);

    if let Err(e) = logger.log_with_calculation(
        request_id,
        provider_id.to_string(),
        app_type.to_string(),
        model.to_string(),
        request_model.to_string(),
        pricing_model.to_string(),
        usage,
        multiplier,
        latency_ms,
        first_token_ms,
        status_code,
        session_id,
        None, // provider_type
        is_streaming,
        None,
    ) {
        log::warn!("[USG-001] 记录使用量失败: {e}");
    }
}

#[cfg(test)]
#[path = "handlers/image_edits_tests.rs"]
mod image_edits_tests;

#[cfg(test)]
mod tests {
    use super::{
        body_looks_like_sse, build_chat_proxy_error_response, build_codex_proxy_error_response,
        build_external_codex_official_oauth_provider,
        chat_completion_to_response_from_verified_profile, chat_sse_to_response_value,
        classify_body_for_diagnostics, codex_catalog_models_response, codex_proxy_error_json,
        codex_proxy_error_status, codex_request_classification_fields,
        collect_anthropic_message_with_limit, collect_request_body_with_limit,
        create_codex_chat_sse_stream_from_verified_profile,
        decode_and_record_codex_inbound_encoding, decode_codex_request_body_with_limit,
        external_openai_api_models_response, external_openai_api_unsupported_response,
        is_codex_desktop_request, is_verified_codex_desktop_request, mark_external_openai_headers,
        request_is_literal_continue, resolve_codex_image_generation_provider,
        resolve_external_codex_router_raw_target, resolve_external_codex_router_target,
        resolve_forward_error_provider_for_logging, resolve_forward_error_route_provider,
        responses_response_to_compaction_sse, responses_response_to_completed_sse,
        responses_response_to_full_sse, responses_sse_to_response_value,
        should_handle_as_codex_client, should_use_claude_transform_streaming, track_turn,
        transform, upstream_body_parse_error,
    };
    use crate::{
        app_config::AppType,
        database::Database,
        protocol_compatibility::{
            compile_provider_probe_candidate_for_model, ProbeReadiness, ProbeTargetKey,
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord, TransportKind,
        },
        provider::{Provider, ProviderMeta},
        proxy::{
            external_openai_api::{
                self, ExternalOpenAiApiBackendType, ExternalOpenAiApiProfile,
                ExternalOpenAiApiProfileUpdate,
            },
            failover_switch::FailoverSwitchManager,
            handler_context::RequestContext,
            provider_router::ProviderRouter,
            providers::{
                codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore,
                should_convert_codex_responses_to_chat,
            },
            server::ProxyState,
            types::{ProxyConfig, ProxyStatus},
            ProxyError,
        },
    };
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use bytes::Bytes;
    use futures::StreamExt;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn transformed_sse_collection_enforces_response_budget() {
        use crate::proxy::providers::streaming_responses::{
            create_anthropic_event_stream_from_responses,
            create_anthropic_sse_stream_from_responses,
        };

        let json = Bytes::from_static(
            br#"{"id":"resp_1","model":"test","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}]}"#,
        );
        let upstream = || {
            let bytes = json.clone();
            futures::stream::once(async move { Ok::<_, std::io::Error>(bytes) })
        };
        let wire_chunks = create_anthropic_sse_stream_from_responses(upstream())
            .collect::<Vec<_>>()
            .await;
        let wire_size = wire_chunks
            .iter()
            .map(|item| item.as_ref().unwrap().len())
            .sum();
        let events =
            || create_anthropic_event_stream_from_responses(upstream(), None, None, wire_size);
        let message = collect_anthropic_message_with_limit(events(), wire_size)
            .await
            .expect("message at the exact transformed SSE budget");
        assert_eq!(message.pointer("/content/0/text"), Some(&json!("hello")));
        let wire = wire_chunks
            .into_iter()
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect::<Vec<_>>();
        assert_eq!(
            message,
            super::transform_codex_anthropic::anthropic_sse_to_message_value(
                std::str::from_utf8(&wire).expect("UTF-8 SSE"),
            )
            .unwrap()
        );
        let error = collect_anthropic_message_with_limit(events(), wire_size - 1)
            .await
            .expect_err("converted SSE must be bounded");
        assert!(matches!(error, ProxyError::ResponseBodyTooLarge(size) if size == wire_size));
    }

    #[tokio::test]
    async fn raw_request_body_collection_rejects_bytes_over_limit() {
        let body = || {
            axum::body::Body::from_stream(futures::stream::iter([
                Ok::<_, std::convert::Infallible>(Bytes::from_static(b"123")),
                Ok(Bytes::from_static(b"45")),
            ]))
        };
        let accepted = collect_request_body_with_limit(body(), 5).await.unwrap();
        assert_eq!(accepted, Bytes::from_static(b"12345"));
        let error = collect_request_body_with_limit(body(), 4)
            .await
            .expect_err("body over the raw limit must be rejected");
        assert!(
            matches!(error, ProxyError::InvalidRequest(message) if message.contains("size limit"))
        );
    }

    #[test]
    fn compressed_request_body_rejects_expansion_over_limit() {
        let payload = vec![0u8; 32 * 1024];
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(&payload), 0)
            .expect("compress request payload");
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", HeaderValue::from_static("zstd"));
        let error =
            decode_codex_request_body_with_limit(&mut headers, Bytes::from(compressed), 1024)
                .expect_err("decoded request over the limit must be rejected");
        assert!(
            matches!(error, ProxyError::InvalidRequest(message) if message.contains("decompress"))
        );
    }

    #[test]
    fn desktop_recovery_identity_uses_only_matching_turn_metadata() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let turn = "019c0000-0000-7000-8000-000000000002";
        let other_thread = "019c0000-0000-7000-8000-000000000003";
        let body = json!({"client_metadata": {
            "x-codex-turn-metadata": {"thread_id": thread, "turn_id": turn, "request_kind": "turn"}
        }});
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );

        headers.insert("session-id", HeaderValue::from_static(thread));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );
        headers.insert("session-id", HeaderValue::from_static(other_thread));
        assert!(
            super::desktop_recovery_identity(&headers, &body).is_none(),
            "conflicting session identity must not be treated as a thread-only fallback"
        );

        mark_external_openai_headers(&mut headers);
        assert!(super::desktop_recovery_identity(&headers, &body).is_none());
    }

    #[test]
    fn parsed_desktop_recovery_identity_rejects_duplicate_worker_markers() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let turn = "019c0000-0000-7000-8000-000000000002";
        let body = json!({"client_metadata": {
            "x-codex-turn-metadata": {"thread_id": thread, "turn_id": turn, "request_kind": "turn"}
        }});
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        headers.insert("thread-id", HeaderValue::from_static(thread));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );

        headers.append("x-openai-subagent", HeaderValue::from_static(""));
        headers.append(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        assert!(super::desktop_recovery_identity(&headers, &body).is_none());
    }

    #[test]
    fn desktop_recovery_legacy_thread_fallback_excludes_child_and_non_turn_requests() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        headers.insert("thread-id", HeaderValue::from_static(thread));
        let legacy = json!({"input": "Continue this work"});
        assert_eq!(
            super::desktop_recovery_identity(&headers, &legacy),
            Some((thread.to_owned(), None))
        );

        headers.insert(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        assert!(super::desktop_recovery_identity(&headers, &legacy).is_none());
        headers.remove("x-openai-subagent");

        let child = json!({"client_metadata": {"x-openai-subagent": "collab_spawn"}});
        assert!(super::desktop_recovery_identity(&headers, &child).is_none());

        let background = json!({"client_metadata": {
            "x-codex-turn-metadata": {"request_kind": "background"}
        }});
        assert!(super::desktop_recovery_identity(&headers, &background).is_none());
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"request_kind":"compaction"}"#),
        );
        assert!(super::desktop_recovery_identity(&headers, &legacy).is_none());
    }

    #[test]
    fn forward_daily_limit_records_only_verified_exact_parent_turns() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };

        let raw = r#"error: code=403 reason="DAILY_LIMIT_EXCEEDED" message="daily usage limit exceeded" metadata=map[]"#;
        let normalized = r#"{"error":{"type":"usage_limit_reached","code":"usage_limit_reached","message":"Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.","param":null,"upstream_reason":"DAILY_LIMIT_EXCEEDED"}}"#;
        let typed = r#"{"error":{"code":"usage_limit_reached","message":"The upstream provider's usage limit has been reached."}}"#;
        let temporary = r#"{"error":{"type":"usage_limit_reached","message":"Usage limit reached. Try again later."}}"#;
        let forbidden = r#"{"error":{"type":"usage_limit_reached","message":"Permission denied. Usage limit reached. Try again later."}}"#;
        for (status, error_body, subagent, matching_thread, eligible) in [
            (403, raw, false, true, true),
            (429, normalized, false, true, true),
            (429, typed, false, true, true),
            (403, temporary, false, true, true),
            (403, forbidden, false, true, false),
            (403, raw, true, true, false),
            (429, normalized, false, false, false),
        ] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let session_header = if matching_thread {
                thread.clone()
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            let mut headers = HeaderMap::new();
            headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
            headers.insert("session-id", session_header.parse().unwrap());
            let mut body = json!({"client_metadata": {
                "x-codex-turn-metadata": {
                    "thread_id": thread, "turn_id": turn, "request_kind": "turn"
                }
            }});
            if subagent {
                body["client_metadata"]["x-openai-subagent"] = json!("collab_spawn");
            }

            let context =
                super::desktop_recovery_identity(&headers, &body).map(|(thread_id, turn_id)| {
                    let mut context = final_recovery_context("forward-daily-limit");
                    context.desktop_thread_id = thread_id;
                    context.desktop_turn_id = turn_id;
                    context
                });
            let tracking = context.as_ref().map(track_turn);
            let response = super::finalize_aggressive_recovery(
                Err(ProxyError::UpstreamError {
                    status,
                    body: Some(error_body.into()),
                }),
                context,
                None,
            );
            assert!(
                matches!(response, Err(ProxyError::UpstreamError { status: actual, .. }) if actual == status)
            );
            drop(tracking);

            let candidate = proxy_usage_limit_turns().into_iter().find(|candidate| {
                candidate.thread_id == thread || candidate.thread_id == session_header
            });
            assert_eq!(
                candidate.map(|candidate| (candidate.thread_id, candidate.turn_id)),
                eligible.then(|| (thread.clone(), turn))
            );
            for thread_id in [&thread, &session_header] {
                assert!(!recovery_reserved_for_test(thread_id));
                mark_turn_completed(thread_id);
            }
        }
    }

    #[tokio::test]
    async fn upstream_error_policy_survives_final_response_processing() {
        use crate::proxy::{
            codex_turn_recovery::{
                mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
                RecoveryDecision,
            },
            hyper_client::ProxyResponse,
        };
        use std::io::Write;

        let ctx = codex_error_test_context().await;
        for (status, raw, content_type, encoding, expected, automatic) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit exceeded."}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                "Weekly usage limit reached.",
                "text/plain",
                None,
                true,
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Monthly usage limit reached.","retryable":false}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"permission_denied"}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"permission_denied","message":"Usage limit reached."}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"code":"overloaded_error","message":"Service temporarily unavailable"}}"#,
                "application/json",
                Some("gzip"),
                true,
                true,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"overloaded_error","message":"Request failed","retryable":true},"retryable":false}"#,
                "application/json",
                Some("gzip"),
                true,
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit exceeded; the turn was stopped by the user.","retryable":false}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"},"status":"cancelled"}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"code":"response.pending","error":{"code":"usage_limit_reached","retryable":false}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"usage_limit_reached"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"}}"#,
                "application/json",
                Some("unsupported-coding"),
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"}}"#,
                "Text/Event-Stream; charset=utf-8",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                "event: error\ndata: {\"code\":\"response.pending\"}\n\n",
                "text/plain",
                None,
                false,
                false,
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", content_type.parse().unwrap());
            headers.insert("retry-after", "120".parse().unwrap());
            let body = if encoding == Some("gzip") {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(raw.as_bytes()).unwrap();
                Bytes::from(encoder.finish().unwrap())
            } else {
                Bytes::from_static(raw.as_bytes())
            };
            if let Some(encoding) = encoding {
                headers.insert("content-encoding", encoding.parse().unwrap());
            }
            headers.insert("content-length", body.len().to_string().parse().unwrap());
            let upstream = || ProxyResponse::buffered(status, headers.clone(), body.clone());
            let baseline = super::handle_codex_chat_error_response(upstream(), &ctx, status, None)
                .await
                .unwrap();
            let mut context = final_recovery_context("upstream-before-adapter");
            if automatic {
                // Prove replay eligibility without dispatching an actual replay.
                context.max_recoveries = 0;
            }
            let turn = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(turn.clone());
            let tracking = track_turn(&context);
            let mut decision = None;
            let adapted = super::handle_codex_chat_error_response(
                upstream(),
                &ctx,
                status,
                Some(&mut decision),
            )
            .await;
            assert!(decision.is_some(), "{status} {content_type}: {raw}");
            assert_eq!(
                matches!(decision, Some(RecoveryDecision::Recover(_))),
                automatic,
                "{status} {content_type}: {raw} ({decision:?})",
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));

            let response =
                super::finalize_aggressive_recovery(adapted, Some(context.clone()), decision)
                    .unwrap();
            tracking.hand_off_to_stream();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["content-type"], "application/json");
            assert_eq!(response.headers()["retry-after"], "120");
            assert_eq!(response.headers(), baseline.headers());
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                baseline.into_body().collect().await.unwrap().to_bytes()
            );

            let candidate = proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == context.desktop_thread_id);
            assert_eq!(
                candidate.map(|candidate| candidate.turn_id),
                expected.then_some(turn),
                "{status} {content_type}: {raw} ({decision:?})",
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn adapted_http_error_reuses_one_json_parse_across_encodings_and_sizes() {
        use crate::proxy::{
            codex_turn_recovery::{take_final_http_json_parse_work_for_test, RecoveryDecision},
            hyper_client::ProxyResponse,
        };
        use std::io::Write;

        let ctx = codex_error_test_context().await;
        let status = StatusCode::SERVICE_UNAVAILABLE;
        for padding in [0, super::MAX_RECOVERY_BODY_BYTES / 2] {
            for compressed in [false, true] {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/json".parse().unwrap());
                let mut body = vec![b' '; padding];
                body.extend_from_slice(
                    br#"{"error":{"message":"Request failed","retryable":false}}"#,
                );
                let decoded_len = body.len();
                if compressed {
                    let mut encoder =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                    encoder.write_all(&body).unwrap();
                    body = encoder.finish().unwrap();
                    headers.insert("content-encoding", "gzip".parse().unwrap());
                }
                headers.insert("content-length", body.len().to_string().parse().unwrap());

                let body = Bytes::from(body);
                for _ in 0..3 {
                    take_final_http_json_parse_work_for_test();
                    let upstream = ProxyResponse::buffered(status, headers.clone(), body.clone());
                    let mut decision = None;
                    let response = super::handle_codex_chat_error_response(
                        upstream,
                        &ctx,
                        status,
                        Some(&mut decision),
                    )
                    .await
                    .unwrap();
                    assert_eq!(response.status(), status);
                    assert_eq!(decision, Some(RecoveryDecision::Manual));
                    assert_eq!(
                        take_final_http_json_parse_work_for_test(),
                        (1, decoded_len),
                        "compressed={compressed}, padding={padding}",
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn adapted_http_error_needs_complete_bounded_evidence() {
        use crate::proxy::{
            codex_turn_recovery::{
                proxy_usage_limit_turns, recovery_reserved_for_test, RecoveryDecision,
            },
            hyper_client::ProxyResponse,
            response_grace::RESPONSE_PENDING_GRACE,
        };

        let mut ctx = codex_error_test_context().await;
        ctx.app_config.auto_failover_enabled = true;
        ctx.app_config.non_streaming_timeout = 1;
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let complete_json = Bytes::from_static(br#"{"error":{"message":"Request failed"}}"#);
        for kind in ["over limit", "incomplete", "body read error", "timeout"] {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "application/json".parse().unwrap());
            let response = match kind {
                "over limit" => {
                    let mut large = vec![b' '; super::MAX_RECOVERY_BODY_BYTES];
                    large.extend_from_slice(&complete_json);
                    ProxyResponse::buffered(status, headers, Bytes::from(large))
                }
                "incomplete" => {
                    headers.insert(
                        "content-length",
                        (complete_json.len() + 1).to_string().parse().unwrap(),
                    );
                    ProxyResponse::streamed(
                        status,
                        headers,
                        futures::stream::iter([Ok(complete_json.clone())]),
                    )
                }
                "body read error" => ProxyResponse::streamed(
                    status,
                    headers,
                    futures::stream::iter([
                        Ok(complete_json.clone()),
                        Err(std::io::Error::other("fixture response body read failed")),
                    ]),
                ),
                "timeout" => ProxyResponse::streamed(
                    status,
                    headers,
                    futures::stream::iter([Ok(complete_json.clone())])
                        .chain(futures::stream::pending()),
                ),
                _ => unreachable!(),
            };
            let mut context = final_recovery_context("unreadable-adapted-http-error");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let tracking = track_turn(&context);
            let mut decision = None;
            let result = tokio::time::timeout(
                RESPONSE_PENDING_GRACE + std::time::Duration::from_secs(2),
                super::handle_codex_chat_error_response(
                    response,
                    &ctx,
                    status,
                    Some(&mut decision),
                ),
            )
            .await
            .expect("adapter must enforce the normal response-body deadline");
            assert_eq!(decision, Some(RecoveryDecision::Ignore), "{kind}");
            let result =
                super::finalize_aggressive_recovery(result, Some(context.clone()), decision);
            tracking.hand_off_to_stream();
            if matches!(kind, "body read error" | "timeout") {
                assert!(
                    matches!(result, Err(ProxyError::ResponsePending(_))),
                    "{kind}"
                );
            } else {
                assert_eq!(result.unwrap().status(), status, "{kind}");
            }
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        }
    }

    #[test]
    fn only_winning_messages_provider_reads_original_responses_history_input() {
        let provider = |format: &str| {
            Provider::with_id(
                format.to_string(),
                format.to_string(),
                json!({ "apiFormat": format }),
                None,
            )
        };
        let native = provider("openai_responses");
        let messages = provider("openai_messages");
        for (endpoint, size) in [("/v1/responses", 1), ("/responses/compact", 8192)] {
            let original = || {
                json!({
                    "model": "role-selected-by-client",
                    "input": vec![json!({"role": "user", "content": "original input"}); size],
                    "tools": [{"type": "web_search"}]
                })
            };
            for _ in 0..3 {
                assert!(
                    super::codex_messages_history_request(&native, endpoint, original()).is_none()
                );
            }
            let original = original();
            let original_input = original["input"].as_array().unwrap().as_ptr();
            let captured =
                super::codex_messages_history_request(&messages, endpoint, original).unwrap();
            let captured_input = captured["input"].as_array().unwrap();
            assert_eq!(captured_input.as_ptr(), original_input);
            assert_eq!(captured_input.len(), size);
            assert_eq!(captured_input[0]["content"], "original input");
            assert_eq!(captured.as_object().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn messages_response_stream_shares_payload_with_usage_and_history() {
        let request = json!({"input":[{"type":"message","role":"user",
            "content":[{"type":"input_text","text":"Check status"}]}]});
        let completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_messages",
                "status":"completed",
                "usage":{"input_tokens":21,"output_tokens":5},
                "output":[{"type":"function_call","call_id":"call_status",
                    "name":"get_status","arguments":"{}"}]
            }
        });
        let wire = format!("event: response.completed\r\ndata: {completed}\r\n\r\n");
        for logging in [false, true] {
            let history = std::sync::Arc::new(
                super::super::providers::codex_chat_history::CodexChatHistoryStore::default(),
            );
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
            let collector = logging.then(|| {
                let captured = captured.clone();
                super::SseUsageCollector::new(std::time::Instant::now(), None, move |events, _| {
                    *captured.lock().unwrap() = Some(events);
                })
            });
            let chunks = wire
                .as_bytes()
                .chunks(1)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();
            let frames = super::create_resilient_responses_sse_frames(
                Box::pin(futures::stream::iter(chunks)),
                None,
                None,
                true,
                logging,
            );
            let observed = super::observe_codex_messages_responses(
                frames,
                history.clone(),
                request.clone(),
                collector.clone(),
            )
            .collect::<Vec<_>>()
            .await;
            assert_eq!(observed.len(), 1);
            assert_eq!(observed[0].as_ref().unwrap().as_ref(), wire.as_bytes());

            let mut follow_up = json!({"previous_response_id":"resp_messages","input":[
                {"type":"function_call_output","call_id":"call_status","output":"ok"}]});
            assert_eq!(history.enrich_request(&mut follow_up).await, 1);
            assert_eq!(follow_up["input"][0], request["input"][0]);
            assert_eq!(follow_up["input"][1]["call_id"], "call_status");
            if let Some(collector) = collector {
                collector.finish().await;
                assert_eq!(
                    captured.lock().unwrap().as_deref(),
                    Some(std::slice::from_ref(&completed))
                );
            } else {
                assert!(captured.lock().unwrap().is_none());
            }
        }
    }

    fn parse_responses_sse_events(text: &str) -> Vec<(String, Value)> {
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .filter_map(|block| {
                let mut event = None;
                let mut data = None;
                for line in block.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        event = Some(value.to_string());
                    }
                    if let Some(value) = line.strip_prefix("data: ") {
                        data = Some(value.to_string());
                    }
                }
                let event = event?;
                let payload: Value = serde_json::from_str(&data?).ok()?;
                Some((event, payload))
            })
            .collect()
    }

    fn verified_qwen_chat_profile(db: &Database) -> Provider {
        let provider = Provider {
            id: "qwen-provider".to_string(),
            name: "Qwen Chat".to_string(),
            settings_config: json!({
                "auth": {"OPENAI_API_KEY": "probe-secret"},
                "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
                "base_url": "https://qwen.example/v1"
            }),
            website_url: None,
            category: Some("codex".to_string()),
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };
        let target = qwen_chat_profile_target(&provider);
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_chat",
            "readiness": "verified",
            "branches": [{
                "assessment": {
                    "transport": "open_ai_chat",
                    "baseline": "passed",
                    "streaming": "passed",
                    "forced_tool": "passed",
                    "continuation": "passed"
                },
                "reasoning_shape": {
                    "semantic": "readable",
                    "source": "reasoning_content",
                    "pre_tool_visible_content": "absent"
                },
                "evidence": []
            }]
        }))
        .expect("verified profile");
        assert_eq!(result.readiness, ProbeReadiness::Verified);
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            target, result, 100, 200,
        ))
        .expect("save profile");
        provider
    }

    fn qwen_chat_profile_target(provider: &Provider) -> ProbeTargetKey {
        compile_provider_probe_candidate_for_model(
            provider,
            "qwen-public".to_string(),
            "qwen-mapped".to_string(),
        )
        .expect("compile profile Provider policy")
        .target_key(TransportKind::OpenAiChat)
        .expect("profile target")
    }

    #[tokio::test]
    async fn ordinary_streaming_wiring_uses_verified_raw_reasoning_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Inspect route.\"}}]}\n\ndata: {\"id\":\"chatcmpl_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let bytes = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            std::sync::Arc::new(db),
            200,
        )
        .map(|item| item.expect("converted SSE"))
        .collect::<Vec<_>>()
        .await;
        let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

        assert!(response.contains("event: response.reasoning_text.delta"));
        assert!(!response.contains("event: response.reasoning_summary_text.delta"));
        assert!(response.contains("Visible answer."));
    }

    #[tokio::test]
    async fn streaming_wiring_never_manufactures_summary_from_verified_raw_reasoning() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_desktop_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Inspect route.\"}}]}\n\ndata: {\"id\":\"chatcmpl_desktop_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let bytes = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            std::sync::Arc::new(db),
            200,
        )
        .map(|item| item.expect("converted SSE"))
        .collect::<Vec<_>>()
        .await;
        let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

        assert!(response.contains("event: response.reasoning_text.delta"));
        assert!(!response.contains("event: response.reasoning_summary_text.delta"));
        assert!(response.contains("Visible answer."));
    }

    #[test]
    fn ordinary_non_streaming_wiring_uses_verified_raw_reasoning_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_projection",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Inspect route.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            200,
        )
        .expect("converted response");

        assert_eq!(
            response["output"][0]["content"][0]["type"],
            "reasoning_text"
        );
        assert_eq!(response["output"][0]["summary"], json!([]));
        assert_eq!(
            response["output"][1]["content"][0]["text"],
            "Visible answer."
        );
    }

    #[test]
    fn non_streaming_wiring_never_manufactures_summary_from_verified_raw_reasoning() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_desktop_projection",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Inspect route.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            200,
        )
        .expect("converted response");

        assert_eq!(response["output"][0]["summary"], json!([]));
        assert_eq!(
            response["output"][0]["content"][0]["type"],
            "reasoning_text"
        );
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "Inspect route."
        );
    }

    #[test]
    fn non_streaming_runtime_reasoning_source_drift_expires_profile_before_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_projection_drift",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning": "Changed field.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            150,
        )
        .expect("converted response");

        assert_eq!(response["output"].as_array().unwrap().len(), 1);
        assert_eq!(response["output"][0]["type"], "message");
        let target = qwen_chat_profile_target(&provider);
        assert_eq!(
            db.get_protocol_compatibility_result(&target)
                .unwrap()
                .unwrap()
                .expires_at,
            149
        );
    }

    #[tokio::test]
    async fn streaming_runtime_reasoning_source_drift_expires_profile_after_stream() {
        let db = std::sync::Arc::new(Database::memory().expect("memory database"));
        let provider = verified_qwen_chat_profile(db.as_ref());
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_projection_drift\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning\":\"Changed field.\"}}]}\n\ndata: {\"id\":\"chatcmpl_projection_drift\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let _ = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            db.clone(),
            150,
        )
        .collect::<Vec<_>>()
        .await;

        let target = qwen_chat_profile_target(&provider);
        assert_eq!(
            db.get_protocol_compatibility_result(&target)
                .unwrap()
                .unwrap()
                .expires_at,
            149
        );
    }

    #[tokio::test]
    async fn native_responses_sniffing_preserves_json_and_non_success_bodies() {
        use std::time::Duration;
        let pending = br#"{"error":{"code":"response_pending"}}"#;
        let stream = b"event: response.created\ndata: {}\n\n";
        for (status, wants_stream, mime, wire, expected_mime) in [
            (
                StatusCode::OK,
                true,
                Some("Application/Problem+JSON; charset=utf-8"),
                pending.as_slice(),
                Some("Application/Problem+JSON; charset=utf-8"),
            ),
            (
                StatusCode::OK,
                true,
                None,
                pending.as_slice(),
                Some("application/json"),
            ),
            (StatusCode::OK, false, None, stream.as_slice(), None),
            (
                StatusCode::BAD_GATEWAY,
                true,
                Some("application/json"),
                stream.as_slice(),
                Some("application/json"),
            ),
            (
                StatusCode::BAD_GATEWAY,
                true,
                Some("text/event-stream"),
                stream.as_slice(),
                Some("text/event-stream"),
            ),
            (
                StatusCode::NO_CONTENT,
                true,
                Some("text/event-stream"),
                b"".as_slice(),
                Some("text/event-stream"),
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-request-id", HeaderValue::from_static("preserved"));
            headers.insert(
                "content-length",
                HeaderValue::from_str(&wire.len().to_string()).unwrap(),
            );
            if let Some(mime) = mime {
                headers.insert("content-type", HeaderValue::from_static(mime));
            }
            let response = super::ProxyResponse::streamed(
                status,
                headers,
                futures::stream::iter(fragmented_response_bytes(Bytes::from_static(wire))),
            );
            let (response, is_sse) = super::prepare_native_codex_responses_stream(
                response,
                wants_stream,
                super::StreamingTimeoutConfig {
                    first_byte_timeout: 10,
                    idle_timeout: 10,
                },
            )
            .await;
            assert!(!is_sse);
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok()),
                expected_mime
            );
            assert_eq!(response.headers()["x-request-id"], "preserved");
            assert_eq!(response.headers()["content-length"], wire.len().to_string());
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), response.bytes_with_limit(512))
                    .await
                    .unwrap()
                    .unwrap(),
                wire
            );
        }
    }

    fn fragmented_response_bytes(
        bytes: Bytes,
    ) -> impl Iterator<Item = Result<Bytes, std::io::Error>> + Send + 'static {
        (0..bytes.len()).map(move |index| Ok(bytes.slice(index..index + 1)))
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_sniffing_never_turns_stalled_or_ambiguous_prefix_into_sse() {
        use futures::StreamExt;
        use std::time::Duration;
        let timeouts = super::StreamingTimeoutConfig {
            first_byte_timeout: 7,
            idle_timeout: 3,
        };
        let start = tokio::time::Instant::now();
        let prefix = Bytes::from_static(b"ev");
        let stalled = super::ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter([Ok(prefix.clone())]).chain(futures::stream::pending()),
        );
        let (response, is_sse) =
            super::prepare_native_codex_responses_stream(stalled, true, timeouts).await;
        assert!(!is_sse);
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        let mut body = Box::pin(response.bytes_stream());
        assert_eq!(body.next().await.unwrap().unwrap(), prefix);
        assert_eq!(
            body.next().await.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(body.next().await.is_none());

        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for input_size in [256, 256 * 1024] {
            let prefetched = Bytes::from(vec![b' '; input_size]);
            let polls = Arc::new(AtomicUsize::new(0));
            let stream_polls = polls.clone();
            let stream = futures::stream::iter([
                Ok(prefetched.clone()),
                Ok(Bytes::from_static(b"event: late\n\n")),
            ])
            .inspect(move |_| {
                stream_polls.fetch_add(1, Ordering::Relaxed);
            });
            let response = super::ProxyResponse::streamed(StatusCode::OK, HeaderMap::new(), stream);
            let (response, is_sse) =
                super::prepare_native_codex_responses_stream(response, true, timeouts).await;
            assert!(!is_sse);
            assert!(response.headers().get("content-type").is_none());
            assert_eq!(
                polls.load(Ordering::Relaxed),
                1,
                "do not read the tail to guess framing"
            );
            let mut body = Box::pin(response.bytes_stream());
            assert_eq!(body.next().await.unwrap().unwrap(), prefetched);
            assert_eq!(body.next().await.unwrap().unwrap(), &b"event: late\n\n"[..]);
            assert!(body.next().await.is_none());
            assert_eq!(
                polls.load(Ordering::Relaxed),
                2,
                "forward retained chunks only once"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rebuilt_native_responses_stream_drops_original_content_length_after_replay() {
        use crate::proxy::{
            hyper_client::ProxyResponse,
            providers::streaming_retry::{
                create_resilient_responses_sse_stream_with_context, StreamReconnector,
            },
        };
        let initial = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_initial\",\"status\":\"in_progress\"}}\n\n",
        );
        let replay = Bytes::from_static(concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_replay\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        ).as_bytes());
        let replay_for_connect = replay.clone();
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                let bytes = replay_for_connect.clone();
                Box::pin(async move {
                    Ok(ProxyResponse::buffered(
                        StatusCode::OK,
                        HeaderMap::new(),
                        bytes,
                    ))
                })
            }),
            std::time::Duration::from_secs(1),
        )
        .with_max_retries(1);
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert("content-length", initial.len().into());
        headers.insert("x-request-id", HeaderValue::from_static("preserved"));
        let initial_length = initial.len();
        let stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(futures::stream::iter([Ok(initial)])),
            Some(reconnector),
            None,
            false,
        );
        let response = super::rebuilt_codex_responses_stream(StatusCode::OK, headers, stream);
        assert_eq!(response.status(), StatusCode::OK);
        let response_headers = response.headers().clone();
        let body = response.bytes_with_limit(4096).await.unwrap();
        assert!(body.len() > initial_length);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("recovered"), "{text}");
        assert!(text.contains("event: response.completed"), "{text}");
        assert_eq!(response_headers["content-type"], "text/event-stream");
        assert_eq!(response_headers["x-request-id"], "preserved");
        assert!(!response_headers.contains_key("content-length"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_ribbon_waits_for_stream_replay_and_main_chat_confirmation() {
        use crate::{
            codex_desktop::NativeUsageLimitSnapshot,
            proxy::{
                codex_turn_recovery::{
                    mark_turn_completed, proxy_usage_limit_turns,
                    replace_native_usage_limit_candidates, ribbon_candidate_for_test,
                },
                hyper_client::ProxyResponse,
                providers::streaming_retry::StreamReconnector,
            },
        };
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };
        use tokio::sync::Notify;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = RequestContext::new_with_provider(
            &state,
            &json!({"model": "native-model", "stream": true}),
            &HeaderMap::new(),
            AppType::Codex,
            "Codex",
            "codex",
            Provider::with_id(
                "native-replay".into(),
                "Test Provider".into(),
                json!({}),
                None,
            ),
        )
        .await
        .expect("Codex request context");
        #[derive(Clone, Copy, Debug)]
        enum Handler {
            Native,
            Messages,
            Xai,
        }
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        enum Replay {
            Completed,
            Failed,
            Pending,
        }
        let mut canonical_wire_bytes = HashMap::new();
        for (content_type, replay, handler) in [
            Some("text/event-stream"),
            None,
            Some("application/octet-stream"),
            Some("application/json"),
        ]
        .into_iter()
        .flat_map(|content_type| {
            [Replay::Completed, Replay::Failed, Replay::Pending]
                .map(|replay| (content_type, replay))
        })
        .flat_map(|(content_type, replay)| {
            [Handler::Native, Handler::Messages, Handler::Xai]
                .map(|handler| (content_type, replay, handler))
        }) {
            let mut context = final_recovery_context("native-replay-fence");
            let exact_turn = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(exact_turn.clone());
            // Safe still retries the request, but never starts another turn
            // automatically. A proven stop is actionable through the ribbon.
            context.max_recoveries = 0;
            let thread_id = &context.desktop_thread_id;
            let exact_native_turn: crate::proxy::codex_turn_recovery::ObservedUsageLimitTurn =
                serde_json::from_value(json!({
                    "threadId": thread_id,
                    "turnId": exact_turn,
                    "model": context.desktop_model,
                    "observedAtMs": context.observed_at_ms,
                }))
                .unwrap();
            let proxy_candidates = || {
                proxy_usage_limit_turns()
                    .into_iter()
                    .filter(|candidate| &candidate.thread_id == thread_id)
                    .collect::<Vec<_>>()
            };

            let reconnect_started = Arc::new(Notify::new());
            let release_reconnect = Arc::new(Notify::new());
            let reconnect_calls = Arc::new(AtomicUsize::new(0));
            let reconnector = StreamReconnector::new(
                Box::new({
                    let reconnect_started = reconnect_started.clone();
                    let release_reconnect = release_reconnect.clone();
                    let reconnect_calls = reconnect_calls.clone();
                    move || {
                        let reconnect_started = reconnect_started.clone();
                        let release_reconnect = release_reconnect.clone();
                        let reconnect_calls = reconnect_calls.clone();
                        Box::pin(async move {
                            reconnect_calls.fetch_add(1, Ordering::Relaxed);
                            reconnect_started.notify_one();
                            release_reconnect.notified().await;
                            let bytes = Bytes::from_static(match replay {
                                Replay::Completed => concat!(
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"replayed\"}\n\n",
                                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                                ).as_bytes(),
                                Replay::Failed => b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"stream_error\",\"message\":\"fixture transport failure\"}}}\n\n",
                                Replay::Pending => br#"{"error":{"code":"response_pending"}}"#,
                            });
                            let mut replay_headers = HeaderMap::new();
                            // A genuinely streaming replay can be mislabeled too.
                            replay_headers.insert("content-type", HeaderValue::from_static("application/json"));
                            Ok(ProxyResponse::streamed(StatusCode::OK, replay_headers, futures::stream::iter(fragmented_response_bytes(bytes))))
                        })
                    }
                }),
                Duration::ZERO,
            )
            .with_max_retries(1);
            let initial = Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_initial\",\"status\":\"in_progress\"}}\n\n");
            let mut headers = HeaderMap::new();
            if let Some(content_type) = content_type {
                headers.insert("content-type", HeaderValue::from_static(content_type));
            }
            headers.insert("x-request-id", HeaderValue::from_static("unmodified"));
            headers.insert(
                "content-length",
                HeaderValue::from_str(&initial.len().to_string()).unwrap(),
            );
            let mut expected_headers = headers.clone();
            expected_headers.insert(
                "content-type",
                HeaderValue::from_static("text/event-stream"),
            );
            expected_headers.remove("content-length");
            let upstream = super::CodexTransformUpstream {
                response: ProxyResponse::streamed(
                    StatusCode::OK,
                    headers,
                    futures::stream::iter(fragmented_response_bytes(initial)),
                ),
                stream_reconnect: Some(reconnector),
            };
            let response = tokio::time::timeout(Duration::from_secs(60), async {
                match handler {
                    Handler::Native => {
                        super::handle_native_codex_responses(
                            upstream, &ctx, &state, true, None, false,
                        )
                        .await
                    }
                    Handler::Messages => {
                        super::handle_codex_messages_responses(
                            upstream,
                            &ctx,
                            &state,
                            true,
                            None,
                            json!({"input": "fixture"}),
                        )
                        .await
                    }
                    Handler::Xai => {
                        super::handle_codex_xai_native_responses_rewrite(
                            upstream,
                            &ctx,
                            &state,
                            true,
                            None,
                            super::NativeResponsesTools {
                                tool_context: Default::default(),
                                namespace_map: HashMap::new(),
                            },
                        )
                        .await
                    }
                }
            })
            .await
            .expect("a streaming handler must return before retry settles")
            .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(response.headers(), &expected_headers);
            let body =
                tokio::spawn(
                    async move { response.into_body().collect().await.unwrap().to_bytes() },
                );
            tokio::time::timeout(Duration::from_secs(60), reconnect_started.notified())
                .await
                .expect("stream retry should start before any failure can be published");
            assert!(proxy_candidates().is_empty());
            // An early/stale local failure from the same session must not
            // clear the live retry fence or show up as a native-only action.
            replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                candidates: vec![exact_native_turn.clone()],
                ..Default::default()
            }));
            assert!(proxy_candidates().is_empty());
            assert!(ribbon_candidate_for_test(thread_id).is_none());

            release_reconnect.notify_one();
            let bytes = body.await.unwrap();
            if content_type == Some("text/event-stream") && matches!(handler, Handler::Native) {
                canonical_wire_bytes.insert(replay, bytes.clone());
            } else {
                assert_eq!(
                    &bytes, &canonical_wire_bytes[&replay],
                    "{handler:?} {content_type:?} {replay:?}"
                );
            }
            let text = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(reconnect_calls.load(Ordering::Relaxed), 1);
            let observations = proxy_candidates();
            if replay == Replay::Completed {
                assert!(text.contains("replayed"), "{text}");
                assert!(text.contains("event: response.completed"), "{text}");
                assert!(observations.is_empty());
                assert!(ribbon_candidate_for_test(thread_id).is_none());
            } else if replay == Replay::Pending {
                assert!(text.contains("response_pending"), "{text}");
                assert!(observations.is_empty());
                replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![exact_native_turn.clone()],
                    ..Default::default()
                }));
                assert!(ribbon_candidate_for_test(thread_id).is_none());
            } else {
                assert!(text.contains("event: response.failed"), "{text}");
                assert!(text.contains("stream_error"), "{text}");
                assert!(ribbon_candidate_for_test(thread_id).is_none());
                let [observation] = &observations[..] else {
                    panic!("exactly one exhausted request should need local confirmation: {observations:?}");
                };
                assert_eq!(observation.turn_id, exact_turn);
                for _ in 0..2 {
                    replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                        main_chat_proxy_turns: vec![exact_native_turn.clone()],
                        ..Default::default()
                    }));
                    assert_eq!(
                        ribbon_candidate_for_test(thread_id).as_ref(),
                        Some(observation)
                    );
                    assert_eq!(proxy_candidates(), observations);
                }
            }
            mark_turn_completed(thread_id);
        }
    }

    #[test]
    fn codex_catalog_models_response_keeps_catalog_and_openai_data() {
        let response = codex_catalog_models_response(json!({
            "models": [
                { "slug": "qwen3.6", "display_name": "Qwen 3.6", "context_window": 262144, "upstreamModel": "qwen3.6-upstream" },
                { "model": "deepseek-v4-flash", "display_name": "DeepSeek V4 Flash", "contextWindow": 1000000 },
                { "model": "disabled-model", "enabled": false },
                { "slug": "qwen3.6", "display_name": "duplicate" }
            ]
        }));

        assert_eq!(response["object"], "list");
        assert!(
            response["models"].as_array().is_some(),
            "raw Codex CLI catalog shape must remain present"
        );
        let raw_ids: Vec<_> = response["models"]
            .as_array()
            .expect("raw catalog models array")
            .iter()
            .filter_map(|model| {
                model
                    .get("model")
                    .or_else(|| model.get("slug"))
                    .and_then(|id| id.as_str())
            })
            .collect();
        assert_eq!(raw_ids, vec!["qwen3.6", "deepseek-v4-flash", "qwen3.6"]);
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("OpenAI data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();
        assert_eq!(ids, vec!["deepseek-v4-flash", "qwen3.6"]);
        let qwen = response["data"]
            .as_array()
            .expect("OpenAI data array")
            .iter()
            .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("qwen3.6"))
            .expect("qwen model entry");
        assert_eq!(
            qwen.get("context_window").and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("max_context_window")
                .and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("contextWindow").and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("maxContextWindow")
                .and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("display_name").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert_eq!(
            qwen.get("displayName").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert_eq!(
            qwen.get("name").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert!(
            qwen.get("upstreamModel").is_none(),
            "OpenAI-compatible data[] entries must not expose private upstream model aliases"
        );
        assert!(
            qwen.get("upstream_model").is_none(),
            "OpenAI-compatible data[] entries must not expose private upstream model aliases"
        );
    }

    #[test]
    fn unknown_model_error_attribution_uses_official_raw_route_not_default_route() {
        let provider = Provider::with_id(
            "router".to_string(),
            "Codex Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "deepseek",
                    "routes": [
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "match": { "models": ["gpt-5.6-sol"] },
                            "upstream": {
                                "targetProviderId": "codex-official",
                                "auth": { "source": "managed_codex_oauth" }
                            }
                        },
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.com",
                                "apiKey": "sk-deepseek"
                            }
                        }
                    ]
                }
            }),
            None,
        );

        let official = resolve_forward_error_route_provider(&provider, "unknown")
            .expect("unknown GPT-Live endpoint should attribute to official");
        assert_eq!(official.settings_config["codexResolvedRouteId"], "official");

        let deepseek = resolve_forward_error_route_provider(&provider, "deepseek-v4-flash")
            .expect("explicit third-party model should keep model attribution");
        assert_eq!(deepseek.settings_config["codexResolvedRouteId"], "deepseek");
    }

    #[test]
    fn body_looks_like_sse_detects_unlabeled_sse_prefixes() {
        assert!(body_looks_like_sse("data: {\"id\":\"1\"}\n\n"));
        assert!(body_looks_like_sse("event: message\ndata: {}\n\n"));
        // SSE 规范的另两种字段行也可能打头
        assert!(body_looks_like_sse("id: 1\ndata: {}\n\n"));
        assert!(body_looks_like_sse("retry: 3000\ndata: {}\n\n"));
        // OpenRouter 会在流前发注释行
        assert!(body_looks_like_sse(
            ": OPENROUTER PROCESSING\n\ndata: {}\n\n"
        ));
        // BOM + 前导空白
        assert!(body_looks_like_sse("\u{feff}\n  data: {}\n\n"));
        // HTML 拦截页与普通文本不应误判为 SSE
        assert!(!body_looks_like_sse("<html><body>blocked</body></html>"));
        assert!(!body_looks_like_sse("Bad Gateway"));
        assert!(!body_looks_like_sse(""));
    }

    #[test]
    fn upstream_body_parse_error_carries_field_diagnostics() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("content-type", "text/html".parse().unwrap());
        headers.insert("content-encoding", "gzip".parse().unwrap());
        let parse_err = serde_json::from_str::<serde_json::Value>("<html>").unwrap_err();

        let err = upstream_body_parse_error(
            "Failed to parse upstream response",
            &parse_err,
            &headers,
            "<html>\nblocked</html>",
        );

        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("content-type: text/html"), "{msg}");
                assert!(msg.contains("content-encoding: gzip"), "{msg}");
                assert!(msg.contains("body-bytes: 21"), "{msg}");
                assert!(msg.contains("body-kind: html"), "{msg}");
                assert!(!msg.contains("blocked"), "{msg}");
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn upstream_body_parse_error_marks_missing_headers() {
        let headers = axum::http::HeaderMap::new();
        let parse_err = serde_json::from_str::<serde_json::Value>("data:").unwrap_err();

        let err = upstream_body_parse_error("x", &parse_err, &headers, "data: oops");

        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("content-type: <none>"), "{msg}");
                assert!(msg.contains("content-encoding: <none>"), "{msg}");
                assert!(msg.contains("body-kind: sse"), "{msg}");
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn body_diagnostics_classifies_without_exposing_content() {
        assert_eq!(classify_body_for_diagnostics(""), "empty");
        assert_eq!(classify_body_for_diagnostics("  <HTML>blocked"), "html");
        assert_eq!(classify_body_for_diagnostics("data: {}\n\n"), "sse");
        assert_eq!(classify_body_for_diagnostics("{\"ok\":true}"), "json-like");
        assert_eq!(
            classify_body_for_diagnostics("decoded\u{fffd}payload"),
            "binary-or-encoded"
        );
        assert_eq!(classify_body_for_diagnostics("Bad Gateway"), "text");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_alias() {
        // OpenRouter/Kimi 用 reasoning（字符串），部分网关用对象形态
        let sse = "data: {\"id\":\"c1\",\"model\":\"kimi-k2.6\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"think\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":{\"content\":\"ing\"},\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_details() {
        // MiMo/OpenRouter 等只发 reasoning_details（数组形态）的 provider，
        // 经公共提取器兜底，不能丢思考内容
        let sse = "data: {\"id\":\"c1\",\"model\":\"mimo\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think\"}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"ing\"}],\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn responses_sse_to_response_value_handles_missing_trailing_blank_line() {
        // 错标 SSE 兜底/非规范上游：最后的 response.completed 后没有空行分隔
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_tail\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_tail");
    }

    #[test]
    fn responses_sse_to_response_value_ignores_truncated_trailing_block() {
        // 截断的残余尾块不能破坏已聚合好的完整响应（codex_oauth 路径复用本函数）
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\
\n\
event: response.extra\n\
data: {\"type\":\"resp";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_ok");
    }

    #[test]
    fn chat_sse_to_response_value_skips_azure_placeholder_envelope() {
        // Azure content-filter 前置块带 ""/0 占位，不能冻结 envelope 字段
        let sse = "data: {\"id\":\"\",\"model\":\"\",\"created\":0,\"object\":\"\",\"choices\":[],\"prompt_filter_results\":[]}\n\n\
data: {\"id\":\"chatcmpl-real\",\"model\":\"gpt-5.4\",\"created\":42,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "chatcmpl-real");
        assert_eq!(response["model"], "gpt-5.4");
        assert_eq!(response["created"], 42);
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_null_error_field() {
        // one-api 系网关每个 chunk 都带 "error": null，不能误判为上游错误
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_first_finish_reason_wins() {
        // kimi-k2.6 等会在 tool_use 后再发带 finish_reason 的尾块，
        // 尾块 "stop" 不能覆盖先到的 "tool_calls"（对齐 streaming.rs first-wins）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn chat_sse_to_response_value_unwraps_message_shaped_fake_stream() {
        // 假流式中转把完整 chat.completion 包成单个 SSE 事件（message 而非 delta）
        let sse = "data: {\"id\":\"c1\",\"object\":\"chat.completion\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"full answer\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "full answer");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_message_snapshot_overrides_deltas() {
        // 混合形态：先发增量再发完整 message 快照时，快照覆盖增量（防双计）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"full\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "full");
    }

    #[test]
    fn chat_sse_to_response_value_backfills_sparse_tool_call_ids() {
        // index 空洞的空壳被丢弃；缺 id 的按原始 index 回填 tool_call_{idx}
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"name\":\"f2\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        let tool_calls = response["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(tool_calls.len(), 1, "index 0 的空壳应被丢弃");
        assert_eq!(tool_calls[0]["id"], "tool_call_1");
        assert_eq!(tool_calls[0]["function"]["name"], "f2");
    }

    #[test]
    fn chat_sse_to_response_value_strips_bom_before_parsing() {
        // 嗅探器接受 BOM，块解析也必须剥掉它，否则首个 data 行静默丢失
        let sse = "\u{feff}data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_aggregates_text_finish_reason_and_usage() {
        let sse = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "chatcmpl-1");
        assert_eq!(response["object"], "chat.completion");
        assert_eq!(response["model"], "gpt-5.4");
        assert_eq!(response["choices"][0]["message"]["role"], "assistant");
        assert_eq!(response["choices"][0]["message"]["content"], "Hello");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
        assert_eq!(response["usage"]["prompt_tokens"], 10);
    }

    #[test]
    fn chat_sse_to_response_value_merges_tool_call_argument_fragments() {
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"SF\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        let tool_call = &response["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tool_call["id"], "call_1");
        assert_eq!(tool_call["function"]["name"], "get_weather");
        assert_eq!(tool_call["function"]["arguments"], "{\"city\":\"SF\"}");
        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_content() {
        let sse = "data: {\"id\":\"c1\",\"model\":\"deepseek-r2\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn chat_sse_to_response_value_handles_missing_trailing_blank_line() {
        // 非规范上游/半截流：最后一个事件后没有空行分隔
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_handles_crlf_delimiters() {
        // 真实 HTTP SSE 按规范使用 \r\n\r\n 分隔事件
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\r\n\
\r\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\
\r\n\
data: [DONE]\r\n\
\r\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_propagates_upstream_error_event() {
        let sse = "data: {\"error\":{\"message\":\"rate limited by gateway\",\"code\":429}}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("rate limited by gateway")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_rejects_truncated_stream() {
        // 只有内容增量、无 finish_reason 也无 [DONE]：close-delimited 截断不可
        // 在字节层检测，必须按截断报错而非静默返回半截内容
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"},\"finish_reason\":null}]}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("truncated")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_terminal_semantics_rejects_done_without_finish_reason() {
        // [DONE] 只证明 SSE 传输关闭，不能替代模型的 finish_reason。
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n\
data: [DONE]\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("finish_reason"));
    }

    #[test]
    fn chat_sse_to_response_value_rejects_stream_without_chunks() {
        let err = chat_sse_to_response_value(": keepalive\n\ndata: [DONE]\n\n").unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("No chat completion choices"))
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_rejects_choiceless_stream_despite_done() {
        // metadata/usage-only chunk + [DONE]、全程无 choice payload：
        // 不能凭 [DONE] 包装成空内容假成功（saw_choice 必须以 choice 为证据）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":0,\"total_tokens\":1}}\n\n\
data: [DONE]\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("No chat completion choices"), "{msg}")
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_huge_tool_call_index_does_not_oom() {
        // C1：上游可控的巨大 index 不得 densify 数组（旧实现会 OOM 整个进程）；
        // BTreeMap 只占一个槽，且原始 index 用于回填合成 id
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":4000000000,\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let tool_calls = response["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], "tool_call_4000000000");
        assert_eq!(tool_calls[0]["function"]["name"], "f");
    }

    #[test]
    fn chat_sse_to_response_value_empty_delta_falls_back_to_message_snapshot() {
        // C3：同一 choice 同时带空 delta:{} 与完整 message 快照——不能因 delta 键
        // 存在就短路到空 delta、丢掉 message 内容（finish_reason 还会击穿守卫）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"message\":{\"role\":\"assistant\",\"content\":\"full answer\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "full answer");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_empty_delta_scaffold_does_not_wipe_real_content() {
        // C3 反向陷阱：每个 chunk 都带真内容 delta + 空 message 壳时，不能让空
        // message 触发 clear 抹掉累计内容（delta 非空则优先 delta，不走快照覆盖）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"message\":{},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"},\"message\":{},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi there");
    }

    #[test]
    fn chat_sse_to_response_value_object_form_tool_arguments_preserved() {
        // C16：message 快照里 arguments 作对象回传时序列化保留，不能丢成空输入
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":{\"city\":\"SF\"}}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let args = response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(parsed["city"], "SF");
    }

    #[test]
    fn chat_sse_to_response_value_collects_refusal() {
        // C15：delta.refusal 字符串并入可见内容，避免拒绝响应变空消息假成功
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"I can't help with that.\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(
            response["choices"][0]["message"]["content"],
            "I can't help with that."
        );
    }

    #[test]
    fn chat_sse_to_response_value_maps_legacy_function_call() {
        // C17：legacy function_call → 单个 tool_call，避免 finish_reason
        // function_call 映射成 tool_use 却零工具块卡死 agent
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":null,\"function_call\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"SF\\\"}\"}},\"finish_reason\":\"function_call\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let tc = &response["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["function"]["name"], "get_weather");
        assert_eq!(tc["function"]["arguments"], "{\"city\":\"SF\"}");
    }

    #[test]
    fn chat_sse_to_response_value_event_error_fails_even_after_complete_choice() {
        // C18：event:error（data 无 error 键）即便跟在完整 choice 后也判失败，
        // 不能伪装成成功
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"stop\"}]}\n\n\
event: error\n\
data: {\"message\":\"insufficient_user_quota\",\"code\":429}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("insufficient_user_quota"), "{msg}")
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_empty_error_placeholder() {
        // C12：error 为空对象 / 空消息等占位形状不得误杀成功流
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"error\":{},\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_truncated_residual_after_complete() {
        // C2：完整 finish_reason 块后尾块被掐断（半截 JSON），不能误杀已完整的聚合
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"usage\":{\"prompt_to";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_float_zero_does_not_freeze_envelope() {
        // C14：浮点 0.0 占位的 created 不得冻结 envelope，真值应能覆盖
        let sse = "data: {\"id\":\"\",\"model\":\"\",\"created\":0.0,\"choices\":[]}\n\n\
data: {\"id\":\"chatcmpl-real\",\"model\":\"m\",\"created\":42,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["created"], 42);
        assert_eq!(response["id"], "chatcmpl-real");
    }

    #[test]
    fn chat_sse_to_response_value_synthesizes_id_when_absent() {
        // C9：上游无 id 时合成非空唯一 id，避免下游 dedup 退化成常量碰撞覆盖
        let sse = "data: {\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let r1 = chat_sse_to_response_value(sse).unwrap();
        let r2 = chat_sse_to_response_value(sse).unwrap();
        let id1 = r1["id"].as_str().unwrap();
        let id2 = r2["id"].as_str().unwrap();
        assert!(!id1.is_empty());
        assert_ne!(id1, id2, "两次无 id 聚合应产出不同 id 以避免 dedup 碰撞");
    }

    #[test]
    fn chat_sse_to_response_value_accepts_indented_data_lines() {
        // C4：行首缩进的 data 行（嗅探器宽容接受）也应能被聚合，不静默丢失
        let sse = "  data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn responses_sse_completed_then_trailing_failed_keeps_success() {
        // C8：已拿到 response.completed 后，残余里的完整 response.failed 不得翻车
        // （codex_oauth 聚合路径复用本函数，此前该尾块被忽略=成功）
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[]}}\n\n\
event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n";

        let response = responses_sse_to_response_value(sse).unwrap();
        assert_eq!(response["id"], "resp_ok");
    }

    #[test]
    fn aggregated_chat_sse_round_trips_through_openai_to_anthropic() {
        // 全链路：错标 Content-Type 的 SSE 体 → 聚合 → 既有非流转换器 → Anthropic JSON
        let sse = "data: {\"id\":\"chatcmpl-9\",\"created\":1,\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\n\
data: [DONE]\n\n";

        let aggregated = chat_sse_to_response_value(sse).unwrap();
        let anthropic = transform::openai_to_anthropic(aggregated).unwrap();

        assert_eq!(anthropic["model"], "gpt-5.4");
        assert_eq!(anthropic["content"][0]["type"], "text");
        assert_eq!(anthropic["content"][0]["text"], "Hi");
        assert_eq!(anthropic["stop_reason"], "end_turn");
    }

    #[test]
    fn codex_oauth_responses_force_streaming_even_if_client_sent_false() {
        assert!(should_use_claude_transform_streaming(
            false,
            false,
            "openai_responses",
            true,
        ));
    }

    #[test]
    fn upstream_sse_response_always_uses_streaming_path() {
        assert!(should_use_claude_transform_streaming(
            false,
            true,
            "openai_chat",
            false,
        ));
    }

    #[test]
    fn non_streaming_response_stays_non_streaming_for_regular_openai_responses() {
        assert!(!should_use_claude_transform_streaming(
            false,
            false,
            "openai_responses",
            false,
        ));
    }

    #[test]
    fn external_api_key_takes_precedence_over_codex_user_agent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex-compatible-agent"),
        );
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );

        assert!(!should_handle_as_codex_client(&headers));
    }

    #[test]
    /// External API 专用入口的内部标记必须压过伪装成 Codex 的 User-Agent。
    fn external_api_marker_takes_precedence_over_codex_user_agent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.144.2"),
        );
        mark_external_openai_headers(&mut headers);

        assert!(!should_handle_as_codex_client(&headers));
    }

    #[test]
    /// 没有 External API 标记或 key 的官方 Codex User-Agent 应继续走本地应用入口。
    fn official_codex_user_agent_uses_local_client_context() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_vscode/0.144.2"),
        );

        assert!(should_handle_as_codex_client(&headers));
    }

    #[test]
    /// Codex Desktop 某些 Responses 请求不带 User-Agent，但会带官方指纹头。
    fn missing_user_agent_uses_local_client_context() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"request_kind":"turn"}"#),
        );

        assert!(should_handle_as_codex_client(&headers));
    }

    #[test]
    fn native_responses_encoding_preference_is_recorded_only_after_successful_decode() {
        use super::CodexInboundEncoding;
        use axum::http::{header, Extensions};

        let body = br#"{"model":"gpt-test","input":[]}"#;
        let native_headers = || {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::USER_AGENT,
                HeaderValue::from_static("codex_cli_rs/0.144.2"),
            );
            headers
        };

        for encoding in [None, Some("identity")] {
            let mut headers = native_headers();
            if let Some(encoding) = encoding {
                headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            }
            let mut extensions = Extensions::new();
            assert_eq!(
                decode_and_record_codex_inbound_encoding(
                    &AppType::Codex,
                    &mut headers,
                    Bytes::from_static(body),
                    &mut extensions,
                )
                .expect("decode plain or identity request"),
                Bytes::from_static(body)
            );
            assert_eq!(
                extensions.get::<CodexInboundEncoding>(),
                Some(&CodexInboundEncoding::Plain)
            );
        }

        let compressed = zstd::stream::encode_all(std::io::Cursor::new(body), 0)
            .expect("compress native request");
        let mut compressed_headers = native_headers();
        compressed_headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        compressed_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
        let mut compressed_extensions = Extensions::new();
        assert_eq!(
            decode_and_record_codex_inbound_encoding(
                &AppType::Codex,
                &mut compressed_headers,
                Bytes::from(compressed),
                &mut compressed_extensions,
            )
            .expect("decode native request"),
            Bytes::from_static(body)
        );
        assert!(!compressed_headers.contains_key(header::CONTENT_ENCODING));
        assert!(!compressed_headers.contains_key(header::CONTENT_LENGTH));
        assert_eq!(
            compressed_extensions.get::<CodexInboundEncoding>(),
            Some(&CodexInboundEncoding::Compressed)
        );
        assert_eq!(
            compressed_extensions.clone().get::<CodexInboundEncoding>(),
            Some(&CodexInboundEncoding::Compressed)
        );

        for encoding in ["zstd", "unsupported"] {
            let mut headers = native_headers();
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            let mut extensions = Extensions::new();
            assert!(matches!(
                decode_and_record_codex_inbound_encoding(
                    &AppType::Codex,
                    &mut headers,
                    Bytes::from_static(b"malformed"),
                    &mut extensions,
                ),
                Err(ProxyError::InvalidRequest(_))
            ));
            assert!(extensions.get::<CodexInboundEncoding>().is_none());
        }

        let mut external_headers = native_headers();
        mark_external_openai_headers(&mut external_headers);
        let mut external_key_headers = native_headers();
        external_key_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );
        for (app_type, mut headers) in [
            (AppType::Codex, external_headers),
            (AppType::Codex, external_key_headers),
            (AppType::GrokBuild, native_headers()),
            (AppType::Codex, HeaderMap::new()),
        ] {
            let mut extensions = Extensions::new();
            decode_and_record_codex_inbound_encoding(
                &app_type,
                &mut headers,
                Bytes::from_static(body),
                &mut extensions,
            )
            .expect("decode non-native request");
            assert!(extensions.get::<CodexInboundEncoding>().is_none());
        }
    }

    #[test]
    fn missing_identity_headers_still_require_external_api_auth() {
        assert!(!should_handle_as_codex_client(&HeaderMap::new()));
    }

    #[test]
    fn aggressive_recovery_accepts_only_explicit_desktop_identities() {
        for (header, identity) in [
            ("originator", "Codex Desktop"),
            ("originator", "codex_chatgpt_desktop"),
            ("user-agent", "Codex Desktop/0.144.2"),
            ("user-agent", "codex_chatgpt_desktop/0.144.2"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_str(identity).unwrap());
            assert!(
                is_codex_desktop_request(&headers),
                "expected Desktop identity {identity} to be eligible"
            );
        }

        for identity in [
            "codex_vscode/0.144.2",
            "codex_cli_rs/0.144.2",
            "codex/0.144.2",
            "my-codex-desktop-wrapper/1.0",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::USER_AGENT,
                HeaderValue::from_str(identity).unwrap(),
            );
            assert!(
                !is_codex_desktop_request(&headers),
                "expected non-Desktop identity {identity} to be ineligible"
            );
        }
    }

    #[test]
    fn aggressive_recovery_rejects_external_api_requests_with_spoofed_desktop_identity() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "originator",
            HeaderValue::from_static("codex_chatgpt_desktop"),
        );
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );

        assert!(is_codex_desktop_request(&headers));
        assert!(!is_verified_codex_desktop_request(&headers));

        headers.remove(axum::http::header::AUTHORIZATION);
        mark_external_openai_headers(&mut headers);
        assert!(!is_verified_codex_desktop_request(&headers));
    }

    #[tokio::test]
    async fn exact_desktop_responses_admission_rejections_record_only_passive_tickets() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        use axum::body::Body;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        // Exercise the real size-limit failure without allocating or combining
        // 200 MiB: each frame references the same immutable bytes.
        let frame = Bytes::from_static(&[0; 64 * 1024]);
        let frame_count = super::MAX_REQUEST_BODY_BYTES / frame.len() + 1;
        let too_large = Body::from_stream(futures::stream::iter(
            (0..frame_count).map(move |_| Ok::<_, std::convert::Infallible>(frame.clone())),
        ));
        let read_error = Body::from_stream(futures::stream::once(async {
            Err::<Bytes, _>(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "test client disconnected",
            ))
        }));
        for (path, encoding, body, error_prefix, expected_ticket) in [
            (
                "/responses",
                None,
                Body::from("{"),
                "Failed to parse request body",
                true,
            ),
            (
                "/v1/responses",
                Some("zstd"),
                Body::from("not a zstd frame"),
                "Failed to decompress request body",
                true,
            ),
            (
                "/v1/v1/responses",
                Some("unknown-encoding"),
                Body::from("{}"),
                "Unsupported request content-encoding",
                true,
            ),
            (
                "/codex/v1/responses",
                None,
                too_large,
                "Request body exceeds size limit",
                true,
            ),
            (
                "/v1/responses",
                None,
                read_error,
                "Failed to read request body",
                false,
            ),
        ] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let metadata = json!({"thread_id": thread, "turn_id": turn, "request_kind": "turn"});
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread)
                .header("x-codex-turn-metadata", metadata.to_string());
            if let Some(encoding) = encoding {
                request = request.header("content-encoding", encoding);
            }
            let error = super::handle_responses(
                axum::extract::State(state.clone()),
                request.body(body).unwrap(),
            )
            .await
            .expect_err("admission should still return the original error");
            assert!(matches!(
                error,
                ProxyError::InvalidRequest(message) | ProxyError::Internal(message)
                    if message.starts_with(error_prefix)
            ));
            let tickets: Vec<_> = proxy_usage_limit_turns()
                .into_iter()
                .filter(|ticket| ticket.thread_id == thread)
                .map(|ticket| ticket.turn_id)
                .collect();
            assert_eq!(
                tickets,
                expected_ticket
                    .then_some(turn)
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{path}: {error_prefix}"
            );
            assert!(!recovery_reserved_for_test(&thread));
            if expected_ticket {
                mark_turn_completed(&thread);
            }
        }
    }

    #[test]
    fn admission_tickets_require_unambiguous_exact_main_desktop_post_identity() {
        use crate::proxy::codex_turn_recovery::proxy_usage_limit_turns;
        use axum::http::{Method, Uri};

        let thread = uuid::Uuid::new_v4().to_string();
        let turn = uuid::Uuid::new_v4().to_string();
        let metadata = |request_kind| {
            json!({"thread_id": thread, "turn_id": turn, "request_kind": request_kind})
                .to_string()
                .parse::<HeaderValue>()
                .unwrap()
        };
        let mut exact = HeaderMap::new();
        exact.insert(
            "originator",
            HeaderValue::from_static("codex_chatgpt_desktop"),
        );
        exact.insert("thread-id", thread.parse().unwrap());
        exact.insert("x-codex-turn-metadata", metadata("turn"));
        let responses = Uri::from_static("/v1/responses");
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let observe = |app, method, path, headers| {
            super::observe_desktop_admission_failure(app, method, path, headers, observed_at_ms);
        };
        observe(&AppType::GrokBuild, &Method::POST, &responses, &exact);
        observe(&AppType::Codex, &Method::GET, &responses, &exact);
        for path in ["/v1/responses/compact", "/v1/chat/completions"] {
            let path = Uri::from_static(path);
            super::observe_desktop_admission_failure(
                &AppType::Codex,
                &Method::POST,
                &path,
                &exact,
                observed_at_ms,
            );
        }
        let observe_responses = |headers: &HeaderMap| {
            super::observe_desktop_admission_failure(
                &AppType::Codex,
                &Method::POST,
                &responses,
                headers,
                observed_at_ms,
            );
        };
        let mut headers = exact.clone();
        headers.remove("originator");
        observe_responses(&headers);
        let mut headers = exact.clone();
        headers.remove("x-codex-turn-metadata");
        // A thread header alone (including a turn described only by the
        // unreadable body) is not exact evidence.
        observe_responses(&headers);
        for request_kind in ["compaction", "background", "unknown"] {
            let mut headers = exact.clone();
            headers.insert("x-codex-turn-metadata", metadata(request_kind));
            observe_responses(&headers);
        }
        let mut headers = exact.clone();
        headers.append("x-openai-subagent", HeaderValue::from_static(""));
        observe_responses(&headers);
        headers.append(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        observe_responses(&headers);
        assert!(proxy_usage_limit_turns()
            .into_iter()
            .all(|ticket| ticket.thread_id != thread));
    }

    #[tokio::test]
    async fn exact_main_turn_orchestration_configuration_failure_remains_recoverable() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        // No usable provider is configured. Routing rejects this profile
        // before forming a RequestContext, but Desktop still sees a stop.
        for stream in [true, false] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread)
                .body(axum::body::Body::from(
                    json!({
                        "model": "ccsm-orch/missing-profile",
                        "stream": stream,
                        "input": [{"role":"user","content":"test task"}],
                        "client_metadata": {"x-codex-turn-metadata": {
                            "thread_id": thread, "turn_id": turn, "request_kind": "turn"
                        }}
                    })
                    .to_string(),
                ))
                .unwrap();
            let result =
                super::handle_responses(axum::extract::State(state.clone()), request).await;
            assert!(matches!(result, Err(ProxyError::ConfigError(_))));
            assert_eq!(
                proxy_usage_limit_turns()
                    .into_iter()
                    .filter(|candidate| candidate.thread_id == thread)
                    .map(|candidate| candidate.turn_id)
                    .collect::<Vec<_>>(),
                [turn],
            );
            assert!(!recovery_reserved_for_test(&thread));
            mark_turn_completed(&thread);
        }
    }

    #[tokio::test]
    async fn external_orchestration_aliases_require_auth_before_execution_or_recovery() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let mut orchestration = crate::orchestration::fixture();
        orchestration
            .default_mode_by_app
            .insert("codex".to_string(), "orchestrated".to_string());
        db.save_orchestration_settings(&orchestration)
            .expect("save orchestration settings");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("same".to_string()),
                route_id: None,
                default_model: Some("worker".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable external API");
        let state = build_state(db.clone());

        for model in ["ccsm-orch/test", "ccsm-role/test/worker"] {
            let thread_id = format!("external-orchestration-{}", uuid::Uuid::new_v4());
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread_id)
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({
                        "model": model,
                        "stream": true,
                        "input": [{"role": "user", "content": "test task"}]
                    }))
                    .unwrap(),
                ))
                .unwrap();
            mark_external_openai_headers(request.headers_mut());

            let response = super::handle_responses(axum::extract::State(state.clone()), request)
                .await
                .expect("authentication response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let payload: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(payload["error"]["code"], "external_openai_api_key_missing");
            assert!(!crate::proxy::codex_turn_recovery::recovery_reserved_for_test(&thread_id));
        }

        assert!(db.list_orchestration_runs().unwrap().is_empty());

        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        for (uri, body, handler) in [
            (
                "/v1/responses",
                json!({
                    "model": "ccsm-role/test/worker",
                    "stream": true,
                    "input": [{"role": "user", "content": "test task"}]
                }),
                "responses",
            ),
            (
                "/v1/chat/completions",
                json!({
                    "model": "ccsm-orch/test",
                    "stream": true,
                    "messages": [{"role": "user", "content": "test task"}]
                }),
                "chat",
            ),
            (
                "/v1/responses",
                json!({
                    "model": "worker",
                    "stream": true,
                    "input": [{"role": "user", "content": "ordinary request"}]
                }),
                "responses",
            ),
        ] {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {}", generated.api_key),
                )
                .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let response = if handler == "chat" {
                super::handle_chat_completions(axum::extract::State(state.clone()), request)
                    .await
                    .expect("chat route response")
            } else {
                super::handle_responses(axum::extract::State(state.clone()), request)
                    .await
                    .expect("responses route response")
            };
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let payload: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(
                payload["error"]["code"],
                "external_openai_api_route_not_found"
            );
        }
        assert!(db.list_orchestration_runs().unwrap().is_empty());
    }

    #[test]
    fn recovery_continuation_match_is_exact_and_latest_user_only() {
        assert!(request_is_literal_continue(&json!({
            "input": [{"role": "user", "content": "continue"}]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "continue"}]}]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [
                {"role": "user", "content": "old prompt"},
                {"role": "assistant", "content": "partial answer"},
                {"role": "user", "content": "continue"}
            ]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [
                {"role": "user", "content": "continue"},
                {"role": "assistant", "content": "working"},
                {"type": "function_call", "call_id": "call_1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "done"}
            ]
        })));

        for body in [
            json!({"input": [{"role": "user", "content": "please continue"}]}),
            json!({"input": [{"role": "user", "content": " continue "}]}),
            json!({"input": [{"role": "user", "content": "Continue"}]}),
            json!({"input": [{"role": "assistant", "content": "continue"}]}),
            json!({"input": [{"role": "user", "content": [{"type": "text", "text": "continue"}]}]}),
            json!({"input": [{"role": "user", "content": [
                {"type": "input_text", "text": "continue"},
                {"type": "input_image", "image_url": "data:image/png;base64,AA=="}
            ]}]}),
            json!({"input": [{"type": "function_call_output", "call_id": "call_1", "output": "continue"}]}),
            json!({"input": [
                {"role": "user", "content": "continue"},
                {"role": "user", "content": "new request"},
                {"type": "function_call_output", "call_id": "call_1", "output": "done"}
            ]}),
        ] {
            assert!(
                !request_is_literal_continue(&body),
                "unexpected match: {body}"
            );
        }
    }

    #[test]
    fn unregistered_manual_continue_invalidates_owner_view_without_claiming_owner_submission() {
        use crate::proxy::codex_turn_recovery::{
            capture_owner_continuation_epoch, finish_owner_continuation,
            owner_continuation_epoch_is_current, owner_continuation_is_reserved,
            reserve_owner_continuation, OwnerContinuationOutcome, OwnerContinuationReservation,
            OwnerContinuationStatus,
        };
        let thread_id = format!("manual-continue-epoch-{}", uuid::Uuid::new_v4());
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        let OwnerContinuationReservation::Reserved(operation) =
            reserve_owner_continuation(&epoch, "viewed-base", "owner-operation").unwrap()
        else {
            panic!("first exact owner view must reserve");
        };
        super::begin_recovery_request(
            &thread_id,
            &json!({"input": [{"role": "user", "content": "continue"}]}),
        );
        assert!(!owner_continuation_epoch_is_current(&epoch));
        assert!(!owner_continuation_is_reserved(&operation));
        let receipt = finish_owner_continuation(&operation, OwnerContinuationOutcome::Uncertain);
        assert_eq!(receipt.status, OwnerContinuationStatus::Refused);
        assert!(!receipt.submitted);
        assert!(
            !receipt.mutation_attempted,
            "literal text cannot manufacture an owner commit"
        );
    }

    #[test]
    fn tool_only_bookkeeping_does_not_manufacture_a_new_user_action_epoch() {
        use crate::proxy::codex_turn_recovery::{
            capture_owner_continuation_epoch, owner_continuation_epoch_is_current,
        };
        let thread_id = format!("tool-only-epoch-{}", uuid::Uuid::new_v4());
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        super::begin_recovery_request(
            &thread_id,
            &json!({"previous_response_id": "response-id", "input": [{"type": "function_call_output", "call_id": "call-id", "output": "done"}]}),
        );
        assert!(owner_continuation_epoch_is_current(&epoch));
        // A subsequent track_turn marks the new transport request active; this
        // boundary alone must not reset logical recovery as if it were a user.
    }

    fn final_recovery_context(label: &str) -> super::TurnRecoveryContext {
        let thread_id = format!("{label}-{}", uuid::Uuid::new_v4());
        super::TurnRecoveryContext {
            session_id: thread_id.clone(),
            desktop_thread_id: thread_id,
            desktop_turn_id: None,
            recovery_id: uuid::Uuid::new_v4().to_string(),
            observed_at_ms: chrono::Utc::now().timestamp_millis(),
            model: "test-model".to_string(),
            desktop_model: "test-model".to_string(),
            provider_id: "test-provider".to_string(),
            durable_provider_id: "test-provider".to_string(),
            provider_fingerprint: "test-fingerprint".to_string(),
            desktop_eligible: true,
            max_recoveries: 2,
        }
    }

    fn observed_recovery_tool_step(label: &str, budget: u32) -> super::TurnRecoveryContext {
        use crate::proxy::codex_turn_recovery::{
            authorize_recovery_commit_for_test, observe_responses_turn_json, track_turn,
        };

        let mut context = final_recovery_context(label);
        context.max_recoveries = budget;
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(authorize_recovery_commit_for_test(&context));
        super::begin_recovery_request(
            &context.desktop_thread_id,
            &json!({"input": [{"role": "user", "content": "continue"}]}),
        );
        context.recovery_id.push_str("-tool-step");
        context.observed_at_ms += 1;
        let tracked = track_turn(&context);
        observe_responses_turn_json(
            &json!({
                "status": "completed",
                "output": [{"type": "function_call", "id": "item-1", "call_id": "call-1", "name": "shell", "arguments": "{}"}]
            }),
            &context,
        );
        drop(tracked);
        context
    }

    #[test]
    fn incremental_recovery_followups_preserve_the_spent_attempt_budget() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, recovery_reserved_for_test,
            track_turn,
        };

        for (label, body) in [
            (
                "cursor-tool-output",
                json!({"previous_response_id": "resp-1", "input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
            ),
            (
                "tool-output",
                json!({"input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
            ),
            (
                "assistant-only",
                json!({"input": [{"role": "assistant", "content": "working"}]}),
            ),
            ("empty-array", json!({"input": []})),
            ("empty-string", json!({"input": ""})),
            (
                "empty-user-message",
                json!({"input": [{"role": "user", "content": ""}]}),
            ),
            (
                "empty-user-parts",
                json!({"input": [{"role": "user", "content": []}]}),
            ),
            ("unknown", json!({})),
        ] {
            let mut context = observed_recovery_tool_step(label, 1);
            super::begin_recovery_request(&context.desktop_thread_id, &body);
            context.recovery_id.push_str("-followup");
            context.observed_at_ms += 1;
            let tracked = track_turn(&context);
            observe_responses_turn_json(
                &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
                &context,
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}: tool bookkeeping or unknown input must not grant another automatic continuation after the attempt budget was spent"
            );
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn incremental_recovery_followup_uses_the_second_attempt_backoff() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, track_turn,
        };

        crate::usage_events::take_test_stream_activities();
        let mut context = observed_recovery_tool_step("second-incremental-backoff", 3);
        crate::usage_events::take_test_stream_activities();
        super::begin_recovery_request(
            &context.desktop_thread_id,
            &json!({"previous_response_id": "resp-1", "input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
        );
        context.recovery_id.push_str("-followup");
        context.observed_at_ms += 1;
        let tracked = track_turn(&context);
        observe_responses_turn_json(
            &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
            &context,
        );
        let events = crate::usage_events::take_test_stream_activities();
        let scheduled = events
            .iter()
            .find(|event| event.event == "continuation_scheduled")
            .expect("the remaining automatic attempt must be scheduled");
        assert_eq!(scheduled.attempt, 2);
        assert_eq!(scheduled.retry_after_seconds, Some(600));
        drop(tracked);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn actual_new_user_requests_reset_the_spent_recovery_budget() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, recovery_reserved_for_test,
            track_turn,
        };

        for (label, body) in [
            (
                "new-user-message",
                json!({"input": [{"role": "user", "content": "new request"}]}),
            ),
            ("new-user-string", json!({"input": "new request"})),
        ] {
            let mut context = observed_recovery_tool_step(label, 1);
            super::begin_recovery_request(&context.desktop_thread_id, &body);
            context.recovery_id.push_str("-new-user");
            context.observed_at_ms += 1;
            let tracked = track_turn(&context);
            observe_responses_turn_json(
                &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
                &context,
            );
            assert!(
                recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}: a genuinely new user request must have a fresh attempt budget"
            );
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn safe_policy_observes_failure_without_reserving_or_altering_the_stream() {
        crate::usage_events::take_test_stream_activities();
        let mut context = final_recovery_context("safe-failure-diagnostic");
        context.max_recoveries = 0;
        let body = Bytes::from_static(b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"Our servers are currently overloaded. Please try again later.\"}}}\n\n");
        let response = axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(
            !crate::proxy::codex_turn_recovery::recovery_reserved_for_test(
                &context.desktop_thread_id
            )
        );
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_disabled");
    }

    #[tokio::test]
    async fn safe_policy_observes_json_failure_without_reserving_or_altering_the_stream() {
        crate::usage_events::take_test_stream_activities();
        let mut context = final_recovery_context("safe-json-failure-diagnostic");
        context.max_recoveries = 0;
        let body = Bytes::from_static(
            br#"{"object":"response","status":"failed","error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(
            !crate::proxy::codex_turn_recovery::recovery_reserved_for_test(
                &context.desktop_thread_id
            )
        );
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_disabled");
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("continuation_policy_disabled")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn final_response_observer_recovers_logged_idle_timeout_without_keepalive_flood() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-idle-timeout");
        let created = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        );
        let first_chunk = created.clone();
        let upstream = async_stream::stream! {
            yield Ok(first_chunk);
            futures::future::pending::<()>().await;
        };
        let logged_stream = super::create_logged_passthrough_stream(
            upstream,
            "test-final-boundary",
            None,
            crate::proxy::handler_context::StreamingTimeoutConfig {
                first_byte_timeout: 1,
                idle_timeout: 3,
            },
            None,
        );
        let mut response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream; charset=utf-8")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from_stream(logged_stream))
            .unwrap();
        response.extensions_mut().insert(41_u32);
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(response.extensions().get::<u32>(), Some(&41));

        let started = tokio::time::Instant::now();
        let mut stream = Box::pin(response.into_body().into_data_stream());
        assert_eq!(stream.next().await.unwrap().unwrap(), created);
        let mut keepalives = 0;
        let mut timed_out = false;
        // A bounded poll count also catches an expired keepalive deadline that
        // repeatedly yields pings without ever advancing the idle deadline.
        for _ in 0..8 {
            match stream.next().await {
                Some(Ok(bytes)) => {
                    assert_eq!(bytes, Bytes::from_static(b": keep-alive\n\n"));
                    keepalives += 1;
                }
                Some(Err(error)) => {
                    assert!(error.to_string().contains("静默期超时"));
                    timed_out = true;
                    break;
                }
                None => break,
            }
        }
        assert!(timed_out, "keepalives must not suppress the idle timeout");
        assert!((2..=3).contains(&keepalives));
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
        assert!(stream.next().await.is_none());
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        drop(stream);
        // The reservation must survive the stream's normal cleanup.
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_completed_json_preserves_response_and_clears_pending_recovery() {
        use crate::proxy::codex_turn_recovery::recovery_reserved_for_test;
        let context = final_recovery_context("final-json-completed");
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        let body = Bytes::from_static(
            br#"{"object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}]}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
    }

    #[tokio::test]
    async fn final_failed_json_preserves_response_and_schedules_recovery() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-overloaded");
        let body = Bytes::from_static(
            br#"{"object":"response","status":"failed","error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json; charset=utf-8")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_framed_json_classifies_before_the_last_data_frame_is_dropped() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let bytes = Bytes::from_static(
            br#"{"status":"failed","error":{"code":"server_error","message":"overloaded"}}"#,
        );
        for exact_body_size in [true, false] {
            let context = final_recovery_context(&format!("final-framed-json-{exact_body_size}"));
            let body = if exact_body_size {
                axum::body::Body::from(bytes.clone())
            } else {
                axum::body::Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
                    bytes.clone(),
                )]))
            };
            let mut builder = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json");
            if !exact_body_size {
                builder = builder.header("content-length", bytes.len().to_string());
            }
            let response = super::finalize_aggressive_recovery(
                Ok(builder.body(body).unwrap()),
                Some(context.clone()),
                None,
            )
            .unwrap();
            let mut stream = Box::pin(response.into_body().into_data_stream());
            assert_eq!(stream.next().await.unwrap().unwrap(), bytes);
            // Hyper need not poll None once the HTTP framing length is reached.
            drop(stream);
            assert!(recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn adapted_terminal_json_cannot_become_a_ribbon_candidate() {
        use crate::proxy::codex_turn_recovery::{proxy_usage_limit_turns, track_turn};
        for outcome in ["cancelled", "ccswitch_response_result_unknown"] {
            let mut context = final_recovery_context("adapted-terminal-json");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let _tracking = track_turn(&context);
            let error = super::adapted_terminal_json_forward_error(&json!({
                "error": {"type": "authentication_error", "code": outcome, "message": "generic failure"}
            }))
            .expect("the adapter must not flatten a recognized stop");
            assert!(
                super::finalize_aggressive_recovery(Err(error), Some(context.clone()), None)
                    .is_err()
            );
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
        }
        assert!(super::adapted_terminal_json_forward_error(&json!({
            "choices": [{"message": {"content": "cancelled"}}]
        }))
        .is_none());
    }

    #[test]
    fn adapted_retry_denial_preserves_manual_only_error_without_provider_details() {
        const SENTINEL: &str = "[redacted-upstream-fixture]";
        let value = json!({
            "error": {
                "type": "server_error",
                "code": "overloaded_error",
                "message": SENTINEL,
                "retryable": false,
                "debug": {"sample": SENTINEL}
            },
            "request_debug": SENTINEL
        });
        let error = super::adapted_terminal_json_forward_error(&value)
            .expect("explicit retry denial must stay typed before adapter conversion");
        match error {
            ProxyError::UpstreamError { status, body } => {
                assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
                let body = body.expect("structured denial body");
                assert!(!body.contains(SENTINEL));
                let body: Value = serde_json::from_str(&body).expect("valid denial JSON");
                assert_eq!(body["error"]["retryable"], false);
                assert_eq!(body["error"]["code"], "ccswitch_upstream_retry_denied");
                assert!(body.pointer("/error/debug").is_none());
                assert!(body.get("request_debug").is_none());
            }
            other => panic!("expected typed non-retryable upstream error, got {other:?}"),
        }
        let cancelled = json!({
            "type": "response.cancelled",
            "error": {"code": "user_cancelled", "retryable": false}
        });
        assert!(matches!(
            super::adapted_terminal_json_forward_error(&cancelled),
            Some(ProxyError::UpstreamError { body: Some(body), .. }) if body.contains("cancelled")
        ));
        let pending = json!({
            "type": "response.cancelled",
            "error": {"code": "ccswitch_response_result_unknown", "retryable": false}
        });
        assert!(matches!(
            super::adapted_terminal_json_forward_error(&pending),
            Some(ProxyError::ResponsePending(_))
        ));
    }

    #[tokio::test]
    async fn short_clean_eof_cannot_promote_partial_json_to_recovery() {
        use crate::proxy::codex_turn_recovery::{
            proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        for status in [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE] {
            let mut context = final_recovery_context("final-short-json");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let bytes =
                Bytes::from_static(br#"{"status":"failed","error":{"code":"server_error"}}"#);
            let stream = super::observe_final_recovery_body(
                futures::stream::iter([Ok(bytes.clone())]),
                context.clone(),
                Some(bytes.len() as u64 + 1),
                status,
                true,
            );
            let frames = stream.collect::<Vec<_>>().await;
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].as_ref().unwrap(), &bytes);
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
        }
    }

    #[tokio::test]
    async fn final_empty_framed_json_is_observed_without_body_polling() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, recovery_reserved_for_test, track_turn,
        };
        for (status, should_recover) in [
            (StatusCode::OK, true),
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::NO_CONTENT, false),
            (StatusCode::RESET_CONTENT, false),
            (StatusCode::UNAUTHORIZED, false),
        ] {
            for exact_body_size in [true, false] {
                let context = final_recovery_context(&format!(
                    "final-empty-json-{}-{exact_body_size}",
                    status.as_u16()
                ));
                let _tracking = track_turn(&context);
                let body = if exact_body_size {
                    axum::body::Body::empty()
                } else {
                    axum::body::Body::from_stream(futures::stream::empty::<
                        Result<Bytes, std::io::Error>,
                    >())
                };
                let response = axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .header("content-length", "0")
                    .body(body)
                    .unwrap();
                let response =
                    super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                        .unwrap();
                // Hyper skips polling a body framed as empty, so classification
                // must already have happened at the response boundary.
                assert_eq!(
                    recovery_reserved_for_test(&context.desktop_thread_id),
                    should_recover,
                    "status={status}, exact_body_size={exact_body_size}"
                );
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["content-length"], "0");
                assert!(response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty());
                assert_eq!(
                    recovery_reserved_for_test(&context.desktop_thread_id),
                    should_recover
                );
                mark_turn_completed(&context.desktop_thread_id);
            }
        }
    }

    #[tokio::test]
    async fn final_json_auth_status_records_stops_but_not_cancellations_or_hidden_evidence() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        let daily = r#"{"error":{"code":"daily_usage_limit_exceeded","message":"Daily usage limit exceeded."}}"#;
        let oversized = format!("{}{}", " ".repeat(super::MAX_RECOVERY_BODY_BYTES), daily);
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            for (body_text, expected) in [
                (daily, true),
                (
                    r#"{"error":{"code":"authentication_error","message":"Authentication failed."}}"#,
                    true,
                ),
                (
                    r#"{"error":{"code":"permission_denied","message":"Permission denied."}}"#,
                    true,
                ),
                (r#"{"error":{"code":"response_pending"}}"#, false),
                (
                    r#"{"status":"cancelled","error":{"code":"user_cancelled"}}"#,
                    false,
                ),
                (r#"{"error":{"code":"daily_usage_limit_exceeded""#, false),
                ("", true),
                (oversized.as_str(), false),
            ] {
                let mut context = final_recovery_context("final-period-json");
                let turn = uuid::Uuid::new_v4().to_string();
                context.desktop_turn_id = Some(turn.clone());
                let _tracking = track_turn(&context);
                let bytes = Bytes::copy_from_slice(body_text.as_bytes());
                let middle = bytes.len() / 2;
                let chunks =
                    [bytes.slice(..middle), bytes.slice(middle..)].map(Ok::<_, std::io::Error>);
                let response = axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/problem+json")
                    .header("content-length", bytes.len().to_string())
                    .body(axum::body::Body::from_stream(futures::stream::iter(chunks)))
                    .unwrap();
                let response =
                    super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                        .unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(
                    response.headers()["content-type"],
                    "application/problem+json"
                );
                assert_eq!(
                    response.into_body().collect().await.unwrap().to_bytes(),
                    bytes
                );
                let candidate = proxy_usage_limit_turns()
                    .into_iter()
                    .find(|candidate| candidate.thread_id == context.desktop_thread_id);
                assert_eq!(
                    candidate.map(|candidate| candidate.turn_id),
                    expected.then_some(turn)
                );
                assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
                mark_turn_completed(&context.desktop_thread_id);
            }
        }
    }

    #[tokio::test]
    async fn final_http_error_requires_complete_evidence_even_when_the_status_is_known() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        for (content_type, bytes, truncated, eligible) in [
            (
                "application/json",
                br#"{"error":{"code":"server_error""#.as_slice(),
                false,
                false,
            ),
            ("application/json", b"".as_slice(), true, false),
            (
                "text/plain",
                b"The turn was stopped by the user.".as_slice(),
                false,
                false,
            ),
            ("text/plain", b"Gateway unavailable".as_slice(), true, false),
            ("text/plain", b"Gateway unavailable".as_slice(), false, true),
        ] {
            let mut context = final_recovery_context("incomplete-http-error");
            let turn_id = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(turn_id.clone());
            let tracking = track_turn(&context);
            let bytes = Bytes::from_static(bytes);
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let frame_error = std::io::Error::other("fixture read interrupted");
            let body = if truncated {
                axum::body::Body::from_stream(futures::stream::iter([
                    Ok(bytes.clone()),
                    Err(frame_error),
                ]))
            } else {
                axum::body::Body::from(bytes.clone())
            };
            let response = axum::response::Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(body)
                .unwrap();
            let result =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            tracking.hand_off_to_stream();
            let collected = result.into_body().collect().await;
            if truncated {
                assert!(collected.is_err());
            } else {
                assert_eq!(collected.unwrap().to_bytes(), bytes);
            }
            assert_eq!(
                proxy_usage_limit_turns()
                    .into_iter()
                    .find(|candidate| candidate.thread_id == context.desktop_thread_id)
                    .map(|candidate| candidate.turn_id),
                eligible.then_some(turn_id),
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn native_http_recovery_leaves_opaque_or_inconsistent_bodies_untouched() {
        use crate::proxy::codex_turn_recovery::{
            proxy_usage_limit_turns, recovery_reserved_for_test,
        };

        let body = Bytes::from_static(br#"{"error":{"code":"overloaded_error"}}"#);
        for (name, value) in [
            ("content-encoding", "identity, unsupported-coding"),
            ("content-type", "Text/Event-Stream; charset=utf-8"),
            ("content-length", "0"),
            ("content-length", "invalid"),
        ] {
            let mut context = final_recovery_context("opaque-native-http-error");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let tracking = track_turn(&context);
            let response = axum::response::Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(name, value)
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            tracking.hand_off_to_stream();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[name], value);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !proxy_usage_limit_turns()
                    .iter()
                    .any(|turn| turn.thread_id == context.desktop_thread_id),
                "{name}: {value}"
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{name}: {value}"
            );
        }
    }

    #[tokio::test]
    async fn messages_bridge_preserves_final_http_error_on_stream_request() {
        use crate::proxy::{
            codex_turn_recovery::{mark_turn_completed, proxy_usage_limit_turns},
            hyper_client::ProxyResponse,
        };

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = codex_error_test_context().await;
        let body = Bytes::from_static(br#"{"error":{"code":"overloaded_error"}}"#);
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let mut context = final_recovery_context("messages-native-http-error");
        context.max_recoveries = 0;
        let turn_id = uuid::Uuid::new_v4().to_string();
        context.desktop_turn_id = Some(turn_id.clone());
        let tracking = track_turn(&context);
        let result = super::handle_codex_messages_responses(
            super::CodexTransformUpstream {
                response: ProxyResponse::buffered(status, headers, body.clone()),
                stream_reconnect: None,
            },
            &ctx,
            &state,
            true,
            None,
            json!({"stream": true}),
        )
        .await;
        let response =
            super::finalize_aggressive_recovery(result, Some(context.clone()), None).unwrap();
        tracking.hand_off_to_stream();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert_eq!(
            proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == context.desktop_thread_id)
                .map(|candidate| candidate.turn_id),
            Some(turn_id),
        );
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn messages_bridge_preserves_explicit_json_on_stream_request() {
        use crate::proxy::{
            hyper_client::ProxyResponse, providers::streaming_retry::StreamReconnector,
        };

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = codex_error_test_context().await;
        let body = Bytes::from_static(br#"{"id":"resp_json","status":"completed","output":[]}"#);
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let reconnector = StreamReconnector::new(
            Box::new(|| panic!("an explicitly JSON response must not trigger stream retry")),
            std::time::Duration::ZERO,
        );
        let response = super::handle_codex_messages_responses(
            super::CodexTransformUpstream {
                response: ProxyResponse::buffered(StatusCode::OK, headers, body.clone()),
                stream_reconnect: Some(reconnector),
            },
            &ctx,
            &state,
            true,
            None,
            json!({"input": "fixture"}),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()["content-type"], "application/json");
        assert!(response
            .extensions()
            .get::<super::RebuiltNativeCodexResponsesSse>()
            .is_none());
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
    }

    #[tokio::test]
    async fn final_json_permanent_http_status_does_not_continue_transient_looking_body() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        let bytes = Bytes::from_static(
            br#"{"error":{"code":"gateway_error","message":"temporarily unavailable"}}"#,
        );
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ] {
            let mut context =
                final_recovery_context(&format!("final-json-http-{}", status.as_u16()));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let response = axum::response::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(bytes.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                bytes
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        }
    }

    #[tokio::test]
    async fn final_json_permanent_failures_and_cancellation_do_not_continue() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        for (label, value) in [
            (
                "authentication",
                serde_json::json!({"status":"failed","error":{"code":"invalid_api_key"}}),
            ),
            (
                "quota",
                serde_json::json!({"status":"failed","error":{"code":"insufficient_quota"}}),
            ),
            ("cancelled", serde_json::json!({"status":"cancelled"})),
            (
                "content-filter",
                serde_json::json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"}}),
            ),
        ] {
            let mut context = final_recovery_context(&format!("final-json-{label}"));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let body = Bytes::from(serde_json::to_vec(&value).unwrap());
            let response = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn final_unknown_or_oversized_json_is_preserved_without_continuation() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        let oversized = Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "status":"failed",
                "error":{"code":"server_error","message":"overloaded"},
                "padding":"x".repeat(super::MAX_RECOVERY_BODY_BYTES),
            }))
            .unwrap(),
        );
        for (label, body) in [
            (
                "unknown",
                Bytes::from_static(br#"{"message":"ordinary JSON"}"#),
            ),
            ("invalid", Bytes::from_static(b"not valid JSON")),
            ("oversized", oversized),
        ] {
            let mut context = final_recovery_context(&format!("final-json-{label}"));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let chunks = body
                .chunks(1024)
                .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();
            let response = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from_stream(futures::stream::iter(chunks)))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn final_json_transport_error_is_preserved_and_schedules_recovery() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-transport-error");
        let upstream = futures::stream::iter([
            Ok(Bytes::from_static(b"{\"status\":")),
            Err(std::io::Error::other("connection interrupted")),
        ]);
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(upstream))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        let mut stream = Box::pin(response.into_body().into_data_stream());
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Bytes::from_static(b"{\"status\":")
        );
        assert!(stream
            .next()
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("connection interrupted"));
        assert!(stream.next().await.is_none());
        drop(stream);
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_json_overflow_then_error_preserves_the_spent_recovery_budget() {
        use crate::proxy::codex_turn_recovery::{
            authorize_recovery_commit_for_test, begin_turn, mark_turn_completed,
            recovery_reserved_for_test,
        };
        let mut context = final_recovery_context("final-json-overflow-error");
        context.max_recoveries = 1;
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        assert!(authorize_recovery_commit_for_test(&context));
        begin_turn(&context.desktop_thread_id, true);
        context.recovery_id.push_str("-next-request");
        context.observed_at_ms += 1;
        let upstream = futures::stream::iter([
            Ok(Bytes::from(vec![b' '; super::MAX_RECOVERY_BODY_BYTES + 1])),
            Err(std::io::Error::other("connection interrupted")),
        ]);
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(upstream))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert!(response.into_body().collect().await.is_err());
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_truncated_json_schedules_recovery_without_changing_bytes() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-truncated");
        let bytes = Bytes::from_static(b"{\"status\":\"failed\",\"error\":");
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(bytes.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            bytes
        );
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn final_response_processing_errors_recover_transient_failures_only() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, mark_turn_completed, recovery_reserved_for_test, track_turn,
        };
        let mut context = final_recovery_context("final-processing-error");
        let _tracking = track_turn(&context);
        let result = super::finalize_aggressive_recovery(
            Err(ProxyError::Timeout("upstream read".to_string())),
            Some(context.clone()),
            None,
        );
        assert!(matches!(result, Err(ProxyError::Timeout(_))));
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        drop(_tracking);
        begin_turn(&context.desktop_thread_id, true);
        context.recovery_id.push_str("-next-request");
        context.observed_at_ms += 1;
        let _tracking = track_turn(&context);

        let result = super::finalize_aggressive_recovery(
            Err(ProxyError::AuthError("expired".to_string())),
            Some(context.clone()),
            None,
        );
        assert!(matches!(result, Err(ProxyError::AuthError(_))));
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn classification_diagnostics_are_boolean_and_secret_free() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_cli/0.148.0"),
        );

        let fields = codex_request_classification_fields(&headers);
        assert!(fields.contains(&("has_user_agent", "true".to_string())));
        assert!(fields.contains(&("user_agent_contains_codex", "true".to_string())));
        assert!(fields.contains(&("has_external_api_key", "false".to_string())));
        assert!(fields.contains(&("force_external_marker", "false".to_string())));
        assert!(fields.contains(&("selected_path", "codex".to_string())));
    }

    #[test]
    fn external_codex_unicode_stats_detects_chinese_without_prompt_leak() {
        let body = json!({
            "instructions": "你是一个中文教学助手。",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "当前页是教材与参考资料页，请用两句话说明应该学什么。Bondy-Murty、West"
                }]
            }]
        });

        let stats = super::collect_external_codex_unicode_stats(&body);

        assert_eq!(stats.text_parts, 2);
        assert!(stats.non_ascii_count > 0);
        assert_eq!(stats.question_mark_count, 0);
        assert_eq!(stats.replacement_char_count, 0);
        assert_ne!(stats.text_hash, "empty");
    }

    #[test]
    fn responses_sse_to_response_value_collects_output_items() {
        let sse = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","model":"gpt-5.4","output":[],"usage":{"input_tokens":10,"output_tokens":2}}}

"#;

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_1");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "hello");
    }

    #[test]
    fn responses_sse_to_response_value_handles_crlf_delimiters() {
        // 真实 HTTP SSE 可能使用 \r\n\r\n 分隔事件，解析器必须同时处理两种分隔符，
        // 否则此路径在任何标准上游（含 Codex OAuth HTTPS 后端）下都会 TransformError。
        let sse = "event: response.output_item.done\r\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}}\r\n\
\r\n\
event: response.completed\r\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_crlf\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\r\n\
\r\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_crlf");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "hi");
    }

    #[test]
    fn responses_sse_to_response_value_collects_output_text_deltas() {
        // Codex OAuth 真实文本响应会以 response.output_text.delta 增量下发；
        // 非流式 OpenAI Chat 兼容层必须能把这些 delta 聚合成完整 assistant message。
        let sse = "event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"po\"}\n\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"ng\"}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_delta\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_delta");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "pong");
    }

    #[test]
    fn responses_sse_to_response_value_keeps_text_deltas_beside_reasoning_item() {
        let sse = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"bounded summary\"}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_reasoning_delta\",\"status\":\"completed\",\"model\":\"deepseek-v4-flash\"}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["type"], "message");
        assert_eq!(
            response["output"][1]["content"][0]["text"],
            "bounded summary"
        );
    }

    #[test]
    fn responses_sse_to_response_value_uses_json_type_for_data_only_events() {
        let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"data-only summary\"}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_data_only\",\"status\":\"completed\",\"model\":\"deepseek-v4-flash\"}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_data_only");
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "data-only summary"
        );
    }

    #[test]
    fn responses_sse_to_response_value_returns_err_on_response_failed() {
        let sse = "event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream blew up\"}}}\n\n";

        let err = responses_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("upstream blew up")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn responses_sse_to_response_value_errors_when_no_completed_event() {
        let sse = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}\n\n";

        assert!(responses_sse_to_response_value(sse).is_err());
    }

    #[test]
    fn completed_sse_wrapper_contains_final_responses_payload() {
        let response = json!({
            "id": "resp_hosted_tool",
            "status": "completed",
            "model": "deepseek-v4-flash",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "done" }]
            }]
        });

        let body = responses_response_to_completed_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.starts_with("event: response.completed\n"));
        let data_line = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("data line");
        let payload: Value = serde_json::from_str(data_line).expect("sse payload json");
        assert_eq!(payload["type"], "response.completed");
        assert_eq!(payload["response"]["id"], "resp_hosted_tool");
        assert_eq!(
            payload["response"]["output"][0]["content"][0]["text"],
            "done"
        );
    }

    #[test]
    fn full_sse_wrapper_emits_complete_responses_lifecycle() {
        let response = json!({
            "id": "resp_hosted_tool",
            "object": "response",
            "created_at": 1234,
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "rs_resp_hosted_tool",
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "thinking" }]
                },
                {
                    "id": "resp_hosted_tool_msg",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done", "annotations": [] }]
                },
                {
                    "id": "fc_call_0",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_0",
                    "name": "web_search",
                    "arguments": r#"{"query":"test"}"#
                }
            ],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "output_tokens_details": { "reasoning_tokens": 3 }
            }
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        // 生命周期顺序：created → in_progress → items → completed
        assert!(text.starts_with("event: response.created\n"));
        let created_idx = text.find("response.created").expect("created event");
        let in_progress_idx = text
            .find("response.in_progress")
            .expect("in_progress event");
        let reasoning_added_idx = text
            .find("response.output_item.added")
            .expect("reasoning added");
        let message_added_idx = text
            .find("\"id\":\"resp_hosted_tool_msg\"")
            .expect("message item");
        let function_done_idx = text
            .find("response.function_call_arguments.done")
            .expect("function args done");
        let completed_idx = text.find("response.completed").expect("completed event");
        assert!(created_idx < in_progress_idx);
        assert!(in_progress_idx < reasoning_added_idx);
        assert!(reasoning_added_idx < message_added_idx);
        assert!(message_added_idx < function_done_idx);
        assert!(function_done_idx < completed_idx);

        // 每个 item 都有 added 与 done 对（只统计 event: 行，data 里的 type 字段不计）
        assert_eq!(
            text.matches("event: response.output_item.added\n").count(),
            3,
            "one added per output item"
        );
        assert_eq!(
            text.matches("event: response.output_item.done\n").count(),
            3,
            "one done per output item"
        );
        assert_eq!(
            text.matches("event: response.reasoning_summary_text.done\n")
                .count(),
            1
        );
        assert_eq!(
            text.matches("event: response.output_text.done\n").count(),
            1
        );
        // 文本以一次性 delta 重放（与真实流式增量路径一致）
        assert_eq!(
            text.matches("event: response.output_text.delta\n").count(),
            1
        );
        assert_eq!(
            text.matches("event: response.reasoning_summary_text.delta\n")
                .count(),
            1
        );

        // completed 事件携带完整最终 response
        let data_line = text
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("completed data line");
        let payload: Value = serde_json::from_str(data_line).expect("sse payload json");
        assert_eq!(payload["type"], "response.completed");
        assert_eq!(payload["response"]["status"], "completed");
        assert_eq!(payload["response"]["usage"]["output_tokens"], 5);

        // added 使用 in_progress 形态，done 使用最终 completed 形态。
        let events = parse_responses_sse_events(&text);
        let function_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("fc_call_0")
            })
            .expect("function added event");
        let function_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("fc_call_0")
            })
            .expect("function done event");
        assert!(function_added < function_done);
        assert_eq!(events[function_added].1["item"]["status"], "in_progress");
        assert_eq!(events[function_added].1["item"]["arguments"], "");
        assert_eq!(events[function_done].1["item"]["status"], "completed");
        assert_eq!(
            events[function_done].1["item"]["arguments"],
            r#"{"query":"test"}"#
        );
    }

    #[test]
    fn full_sse_wrapper_replays_custom_and_tool_search_input_lifecycle() {
        let response = json!({
            "id": "resp_tools",
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "ctc_custom_0",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_custom",
                    "name": "codex_app__automation_update",
                    "input": r#"{"id":"1"}"#
                },
                {
                    "id": "tsc_0",
                    "type": "tool_search_call",
                    "status": "completed",
                    "call_id": "call_search",
                    "execution": "client",
                    "arguments": { "query": "find tools", "limit": 5 }
                }
            ]
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");
        let events = parse_responses_sse_events(&text);

        let custom_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("ctc_custom_0")
            })
            .expect("custom added event");
        let custom_input_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.custom_tool_call_input.done"
                    && payload["item_id"] == "ctc_custom_0"
            })
            .expect("custom input done event");
        let custom_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("ctc_custom_0")
            })
            .expect("custom done event");
        assert!(custom_added < custom_input_done);
        assert!(custom_input_done < custom_done);
        assert_eq!(events[custom_added].1["item"]["status"], "in_progress");
        assert_eq!(events[custom_added].1["item"]["input"], "");
        assert_eq!(events[custom_input_done].1["input"], r#"{"id":"1"}"#);
        assert_eq!(events[custom_done].1["item"]["status"], "completed");
        assert_eq!(events[custom_done].1["item"]["input"], r#"{"id":"1"}"#);

        let search_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("tsc_0")
            })
            .expect("tool_search added event");
        let search_args_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.function_call_arguments.done" && payload["item_id"] == "tsc_0"
            })
            .expect("tool_search arguments done event");
        let search_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("tsc_0")
            })
            .expect("tool_search done event");
        assert!(search_added < search_args_done);
        assert!(search_args_done < search_done);
        assert_eq!(events[search_added].1["item"]["status"], "in_progress");
        assert_eq!(events[search_added].1["item"]["arguments"], json!({}));
        let search_arguments: Value = serde_json::from_str(
            events[search_args_done].1["arguments"]
                .as_str()
                .expect("arguments string"),
        )
        .expect("arguments json");
        assert_eq!(search_arguments, json!({"limit": 5, "query": "find tools"}));
        assert_eq!(events[search_done].1["item"]["status"], "completed");
        assert_eq!(
            events[search_done].1["item"]["arguments"]["query"],
            "find tools"
        );
    }

    #[test]
    fn full_sse_wrapper_handles_empty_output_and_fallback_ids() {
        let response = json!({
            "id": "resp_empty",
            "status": "completed",
            "model": "kimi-k3"
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("event: response.created\n"));
        assert!(text.contains("event: response.in_progress\n"));
        // 无 output：只有 created/in_progress/completed 三个事件
        assert_eq!(text.matches("event: response.").count(), 3);
        // completed 事件是最后一块（事件块以空行结尾）
        let completed_block = text.trim_end().rsplit("\n\n").next().unwrap_or("");
        assert!(completed_block.starts_with("event: response.completed\n"));
    }

    #[test]
    fn full_sse_wrapper_round_trips_through_responses_aggregator() {
        let response = json!({
            "id": "resp_round_trip",
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "rs_resp_round_trip",
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "thinking" }]
                },
                {
                    "id": "resp_round_trip_msg",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done", "annotations": [] }]
                }
            ],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "output_tokens_details": { "reasoning_tokens": 3 }
            }
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");
        let parsed = responses_sse_to_response_value(text).expect("round-trip parse");

        assert_eq!(parsed["id"], "resp_round_trip");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["usage"]["output_tokens"], 5);
        assert_eq!(parsed["output"][0]["type"], "reasoning");
        assert_eq!(parsed["output"][1]["type"], "message");
        assert_eq!(parsed["output"][1]["content"][0]["text"], "done");
    }

    #[test]
    fn compaction_sse_wrapper_emits_exactly_one_compaction_item_then_completed() {
        let response = json!({
            "id": "resp_compaction",
            "status": "completed",
            "model": "deepseek-v4-flash",
            "output": [{
                "type": "compaction",
                "encrypted_content": "ocx1:YWJj"
            }]
        });

        let body = responses_response_to_compaction_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("event: response.output_item.done\n"));
        assert!(text.contains("event: response.completed\n"));
        let done_line = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("done data line");
        let done: Value = serde_json::from_str(done_line).expect("done payload json");
        assert_eq!(done["type"], "response.output_item.done");
        assert_eq!(done["item"]["type"], "compaction");
        assert!(text.contains("resp_compaction"));
    }

    #[test]
    fn native_responses_sse_is_adapted_to_compaction_sse_without_switching_wire() {
        let upstream = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"deepseek summary\"}]}}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_deepseek\",\"model\":\"deepseek-v4-flash\"}}\n\n";
        let responses = responses_sse_to_response_value(upstream).expect("responses value");
        let compaction =
            crate::proxy::providers::transform_codex_chat::responses_to_compaction_response(
                responses,
            )
            .expect("compaction response");
        let body = responses_response_to_compaction_sse(&compaction).expect("compaction sse");
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("\"type\":\"compaction\""));
        assert!(text.contains("event: response.completed\n"));
        assert!(text.contains("resp_deepseek"));
    }

    #[test]
    fn codex_proxy_forward_error_points_to_upstream_connection() {
        let error = ProxyError::ForwardFailed("连接失败: dns lookup failed".to_string());
        let body = codex_proxy_error_json("OpenAI Official", "gpt-5.6-sol", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(!message.contains("CC Switch local proxy failed"));
        assert!(message.contains("OpenAI Codex upstream connection failed"));
        assert!(message.contains("OpenAI Official"));
        assert!(message.contains("gpt-5.6-sol"));
        assert!(message.contains("/responses"));
        assert!(message.contains("dns lookup failed"));
        assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
        assert_eq!(body["error"]["source"], "ccsm");
        assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
        assert_eq!(body["error"]["provider"], "OpenAI Official");
        assert_eq!(body["error"]["model"], "gpt-5.6-sol");
    }

    async fn codex_error_test_context() -> RequestContext {
        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        RequestContext::new_with_provider(
            &state,
            &json!({"model": "gpt-image-2"}),
            &HeaderMap::new(),
            AppType::Codex,
            "Codex",
            "codex",
            Provider::with_id(
                "codex-test".to_string(),
                "OpenAI Official".to_string(),
                json!({}),
                None,
            ),
        )
        .await
        .expect("Codex request context")
    }

    #[tokio::test]
    async fn codex_local_transport_502_is_marked_for_text_and_image_responses() {
        for endpoint in ["/responses", "/v1/images/generations", "/v1/images/edits"] {
            let ctx = codex_error_test_context().await;
            let response = build_codex_proxy_error_response(
                &ctx,
                endpoint,
                &ProxyError::ForwardFailed("TLS handshake failed".to_string()),
            )
            .expect("Codex error response");
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
            assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
            assert_eq!(body["error"]["source"], "ccsm");
            assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
            assert_eq!(body["error"]["provider"], "OpenAI Official");
            assert_eq!(body["error"]["model"], "gpt-image-2");
            assert_eq!(body["error"]["endpoint"], endpoint);
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("TLS handshake failed"));
            assert!(body["error"]["param"].is_null());
        }
    }

    #[tokio::test]
    async fn codex_chat_local_transport_502_has_canonical_source_metadata() {
        let ctx = codex_error_test_context().await;
        let response = build_chat_proxy_error_response(
            &ctx,
            "/v1/chat/completions",
            &ProxyError::ForwardFailed("connection refused".to_string()),
        )
        .expect("Chat error response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
        assert_eq!(body["error"]["source"], "ccsm");
        assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
        assert_eq!(body["error"]["param"], Value::Null);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("connection refused"));
    }

    #[tokio::test]
    async fn codex_converted_html_error_keeps_status_and_retry_after_without_markup() {
        for status_code in [502, 520, 524] {
            for to_responses in [false, true] {
                let ctx = codex_error_test_context().await;
                let status = StatusCode::from_u16(status_code).unwrap();
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "text/html; charset=UTF-8".parse().unwrap());
                headers.insert("retry-after", "120".parse().unwrap());
                headers.insert("cf-ray", "redacted-ray-KUL".parse().unwrap());
                let html = Bytes::from_static(
                    b"<!DOCTYPE html><html><body>redacted diagnostic marker</body></html>",
                );
                headers.insert("content-length", html.len().to_string().parse().unwrap());
                let upstream =
                    crate::proxy::hyper_client::ProxyResponse::buffered(status, headers, html);
                let response = if to_responses {
                    super::handle_codex_chat_error_response(upstream, &ctx, status, None).await
                } else {
                    super::handle_codex_responses_error_response(upstream, &ctx, status).await
                }
                .expect("converted error response");
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["content-type"], "application/json");
                assert_eq!(response.headers()["retry-after"], "120");
                assert_eq!(response.headers()["cf-ray"], "redacted-ray-KUL");
                assert!(!response.headers().contains_key("content-length"));
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&bytes).expect("JSON error");
                let message = body["error"]["message"].as_str().unwrap();
                assert!(message.contains("HTML error page"), "{message}");
                assert!(
                    message.contains(&format!("HTTP {status_code}")),
                    "{message}"
                );
                assert!(!message.contains("<!DOCTYPE"), "{message}");
                assert!(!message.contains("redacted diagnostic marker"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn codex_upstream_http_502_keeps_upstream_identity() {
        let ctx = codex_error_test_context().await;
        let response = build_codex_proxy_error_response(
            &ctx,
            "/responses",
            &ProxyError::UpstreamError {
                status: 502,
                body: Some(
                    json!({"error":{"message":"gateway unavailable","code":"upstream_failure"}})
                        .to_string(),
                ),
            },
        )
        .expect("Codex error response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["upstream_status"], 502);
        assert!(!body["error"].as_object().unwrap().contains_key("source"));
        assert_eq!(body["error"]["code"], "upstream_failure");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gateway unavailable"));
    }

    #[tokio::test]
    async fn codex_response_pending_keeps_424_nonretryable_without_retry_after() {
        let ctx = codex_error_test_context().await;
        let response = build_codex_proxy_error_response(
            &ctx,
            "/responses",
            &ProxyError::ResponsePending("upstream response not received".to_string()),
        )
        .expect("Codex error response");
        assert_eq!(response.status(), StatusCode::FAILED_DEPENDENCY);
        assert!(!response
            .headers()
            .contains_key(axum::http::header::RETRY_AFTER));
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["code"], "cc_switch_response_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
        assert!(!body["error"].as_object().unwrap().contains_key("source"));
    }

    #[test]
    fn codex_proxy_internal_error_keeps_local_proxy_classification() {
        let error = ProxyError::Internal("failed to serialize local response".to_string());
        let body = codex_proxy_error_json("DeepSeek", "deepseek-chat", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("CC Switch local proxy failed"));
        assert!(message.contains("failed to serialize local response"));
    }

    #[test]
    fn codex_image_response_pending_is_result_unknown_and_not_retryable() {
        let error = ProxyError::ResponsePending(
            "connection_closed_before_message_completed after request upload".to_string(),
        );
        let endpoint = "/v1/images/edits";
        let body = codex_proxy_error_json("OpenAI Official", "gpt-image-2", endpoint, &error);

        assert_eq!(
            codex_proxy_error_status(endpoint, &error),
            StatusCode::FAILED_DEPENDENCY
        );
        assert_eq!(body["error"]["code"], "cc_switch_image_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
        assert!(body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("must not be replayed automatically"));
    }

    #[test]
    fn codex_responses_pending_is_result_unknown_not_fake_rate_limit() {
        let error = ProxyError::ResponsePending(
            "connection_closed_before_message_completed after request upload".to_string(),
        );
        let endpoint = "/responses";
        let body = codex_proxy_error_json("OpenAI Official", "gpt-5.6-sol", endpoint, &error);

        assert_eq!(
            codex_proxy_error_status(endpoint, &error),
            StatusCode::FAILED_DEPENDENCY
        );
        assert_eq!(body["error"]["code"], "cc_switch_response_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
    }

    /// 验证 MultiRouter 请求失败时，usage/error 归因回到已命中的 route provider。
    #[test]
    fn codex_forward_error_logging_resolves_multirouter_route_provider() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "openai-official",
                        "label": "OpenAI Official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.5"], "prefixes": ["gpt-"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "provider_config" }
                        }
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &router).expect("save router");

        let target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "base_url": "https://chatgpt.com/backend-api/codex",
                "auth": { "source": "managed_codex_oauth" }
            }),
            None,
        );
        db.save_provider("codex", &target).expect("save target");

        let state = build_state(db);
        let resolved = resolve_forward_error_provider_for_logging(
            &state,
            &AppType::Codex,
            "codex",
            "gpt-5.5",
            &router,
        );

        assert_eq!(resolved.id, "codex-router::route::openai-official");
        assert_eq!(resolved.name, "OpenAI Official");
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            resolved.settings_config["codexResolvedRouteId"],
            "openai-official"
        );
    }

    #[test]
    fn codex_proxy_upstream_error_normalizes_nonstandard_body() {
        let error = ProxyError::UpstreamError {
            status: 502,
            body: Some(
                r#"{"base_resp":{"status_code":2013,"status_msg":"upstream gateway failed"}}"#
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("MiniMax", "abab6.5s", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("upstream_status: HTTP 502"));
        assert!(message.contains("upstream gateway failed"));
        assert_eq!(body["error"]["code"], 2013);
        assert_eq!(body["error"]["upstream_status"], 502);
    }

    #[test]
    fn codex_responses_http_error_types_plaintext_period_limit() {
        let error = ProxyError::UpstreamError {
            status: 403,
            body: Some("daily usage limit exceeded".to_owned()),
        };

        let body = codex_proxy_error_json("Test Provider", "test-model", "/responses", &error);
        let projected = &body["error"];
        assert_eq!(projected["type"], "usage_limit_reached");
        assert_eq!(projected["code"], "usage_limit_reached");
        assert_eq!(projected["upstream_status"], 403);
        assert_eq!(projected["provider"], "Test Provider");
        assert!(projected["message"]
            .as_str()
            .unwrap()
            .contains("daily usage limit exceeded"));
        assert_eq!(
            super::super::providers::codex_terminal::deferred_usage_limit_period("error", &body),
            Some("Daily")
        );

        let image = codex_proxy_error_json(
            "Test Provider",
            "test-model",
            "/v1/images/generations",
            &error,
        );
        assert_eq!(image["error"]["code"], "cc_switch_upstream_error");
    }

    #[test]
    fn codex_responses_http_error_keeps_period_limit_rejections_ineligible() {
        use super::super::providers::codex_terminal::deferred_usage_limit_period;

        for extra in [
            json!({ "retryable": false }),
            json!({ "additionalDetails": "Access denied" }),
            json!({ "additionalDetails": "Billing failed" }),
        ] {
            let mut upstream_error = extra.as_object().unwrap().clone();
            upstream_error.insert("message".to_owned(), json!("Daily usage limit exceeded."));
            upstream_error.insert("type".to_owned(), json!("usage_limit_reached"));
            upstream_error.insert("code".to_owned(), json!("usage_limit_reached"));
            let payload = json!({ "error": upstream_error });
            assert_eq!(deferred_usage_limit_period("error", &payload), None);

            let body = codex_proxy_error_json(
                "Test Provider",
                "test-model",
                "/responses?stream=true",
                &ProxyError::UpstreamError {
                    status: 429,
                    body: Some(payload.to_string()),
                },
            );
            assert_eq!(body["error"]["code"], "usage_limit_reached");
            assert_eq!(body["error"]["retryable"], false);
            assert_eq!(deferred_usage_limit_period("error", &body), None);
        }
    }

    #[test]
    fn codex_proxy_html_error_is_upstream_guidance_not_a_local_proxy_failure() {
        for status in [502, 520, 524] {
            let body = codex_proxy_error_json(
                "Gateway Provider",
                "test-model",
                "/responses",
                &ProxyError::UpstreamError {
                    status,
                    body: Some(
                        "<!DOCTYPE html><html><body>redacted diagnostic marker</body></html>"
                            .to_string(),
                    ),
                },
            );
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("HTML error page"), "{message}");
            assert!(message.contains(&format!("HTTP {status}")), "{message}");
            assert!(
                !message.contains("CC Switch local proxy failed"),
                "{message}"
            );
            assert!(!message.contains("<!DOCTYPE"), "{message}");
            assert!(!message.contains("redacted diagnostic marker"), "{message}");
            assert_eq!(body["error"]["upstream_status"], status);
            assert_eq!(body["error"]["provider"], "Gateway Provider");
            assert_eq!(body["error"]["model"], "test-model");
            assert_eq!(body["error"]["endpoint"], "/responses");
        }
    }

    #[test]
    fn codex_proxy_413_points_to_upstream_not_local_proxy() {
        // 模拟上游渠道商 nginx 因 client_max_body_size 返回的 413 HTML 页面
        // （见 issue #666：长上下文 / 大图 / 大日志撞上游体积上限）
        let error = ProxyError::UpstreamError {
            status: 413,
            body: Some(
                "<html>\r\n<head><title>413 Request Entity Too Large</title></head>\r\n\
                 <body>\r\n<center><h1>413 Request Entity Too Large</h1></center>\r\n\
                 <hr><center>nginx/1.29.6</center>\r\n</body>\r\n</html>"
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("HCAI", "gpt-5.5", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        // 不再误导成「本地代理失败」
        assert!(!message.contains("CC Switch local proxy failed"));
        // 明确指向上游 + 体积超限 + 可操作指引
        assert!(message.contains("413"));
        assert!(message.to_lowercase().contains("upstream"));
        assert!(message.contains("/compact"));
        // 关键：不把整段 nginx HTML 回显给用户
        assert!(!message.contains("<html>"));
        assert!(!message.contains("nginx/1.29.6"));
        // 结构化字段仍然保留，便于程序化消费 / UI 呈现
        assert_eq!(body["error"]["upstream_status"], 413);
        assert_eq!(body["error"]["provider"], "HCAI");
        assert_eq!(body["error"]["model"], "gpt-5.5");
        assert_eq!(body["error"]["endpoint"], "/responses");
    }

    #[test]
    fn codex_proxy_explains_opencode_zen_free_tier_rejection() {
        let error = ProxyError::UpstreamError {
            status: 403,
            body: Some(
                r#"{"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode"}"#
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("OpenCode Zen", "space-bunny-free", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("official OpenCode client"));
        assert!(message.contains("User-Agent or session headers cannot grant access"));
        assert!(message.contains("https://opencode.ai/zen/v1"));
        assert!(message.contains("Provider: OpenCode Zen"));
        assert!(!message.contains("CC Switch local proxy failed"));
        assert_eq!(body["error"]["upstream_status"], 403);
    }

    #[test]
    fn external_models_response_only_exposes_profile_backend_models() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": "https://selected.example/v1",
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save selected provider");
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "other".to_string(),
                "Other".to_string(),
                json!({
                    "base_url": "https://other.example/v1",
                    "api_key": "sk-other",
                    "models": ["hidden-model"]
                }),
                None,
            ),
        )
        .expect("save other provider");
        external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("default-visible".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"visible-model"));
        assert!(ids.contains(&"default-visible"));
        assert!(!ids.contains(&"hidden-model"));
    }

    #[test]
    fn external_models_response_treats_canonical_catalog_as_complete_inventory() {
        for (models, expected) in [
            (json!([]), Vec::<&str>::new()),
            (
                json!([
                    { "model": "included", "contextWindow": 262144 },
                    { "model": "excluded", "enabled": false }
                ]),
                vec!["included"],
            ),
        ] {
            let db = Arc::new(Database::memory().expect("memory db"));
            db.save_provider(
                "codex",
                &Provider::with_id(
                    "catalog-provider".to_string(),
                    "Catalog Provider".to_string(),
                    json!({
                        "model": "stale-model",
                        "defaultModel": "stale-default",
                        "models": ["stale-list-model", "excluded"],
                        "modelList": [{ "id": "stale-object-model" }],
                        "modelCatalog": { "models": models },
                        "model_catalog": { "models": [{ "model": "stale-legacy-catalog" }] }
                    }),
                    None,
                ),
            )
            .expect("save provider");
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type: ExternalOpenAiApiBackendType::Provider,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("catalog-provider".to_string()),
                    route_id: None,
                    default_model: Some("excluded".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db);

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let ids = response["data"]
                .as_array()
                .expect("data array")
                .iter()
                .filter_map(|model| model.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>();

            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn external_models_response_recovers_absent_or_malformed_catalog_inventory() {
        for catalog in [None, Some(json!({ "models": "malformed" }))] {
            let db = Arc::new(Database::memory().expect("memory db"));
            let mut settings = json!({
                "models": ["legacy-model"],
                "modelList": [{ "id": "legacy-object-model" }],
                "defaultModel": "provider-default"
            });
            if let Some(catalog) = catalog {
                settings["modelCatalog"] = catalog;
            }
            db.save_provider(
                "codex",
                &Provider::with_id(
                    "legacy-provider".to_string(),
                    "Legacy Provider".to_string(),
                    settings,
                    None,
                ),
            )
            .expect("save provider");
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type: ExternalOpenAiApiBackendType::Provider,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("legacy-provider".to_string()),
                    route_id: None,
                    default_model: Some("profile-default".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db);

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let ids = response["data"]
                .as_array()
                .expect("data array")
                .iter()
                .filter_map(|model| model.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>();

            assert_eq!(
                ids,
                vec![
                    "legacy-model",
                    "legacy-object-model",
                    "profile-default",
                    "provider-default"
                ]
            );
        }
    }

    fn external_models_reasoning_fixture() -> Value {
        json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high", "max"],
            "defaultEffort": "max",
            "disableAllowed": false,
            "upstream": {
                "format": "reasoning_object",
                "parameter": "reasoning.effort",
                "effortMap": {}
            },
            "source": "detection"
        })
    }

    #[test]
    fn external_models_response_omits_ambiguous_catalog_inventory() {
        let provider = Provider::with_id(
            "ambiguous-catalog".to_string(),
            "Ambiguous Catalog".to_string(),
            json!({"modelCatalog": {"models": [
                {"model": "duplicate", "displayName": "First"},
                {"model": "duplicate", "displayName": "Second"},
                {"model": "excluded", "enabled": false},
                {"model": "included"}
            ]}}),
            None,
        );
        let entries = super::external_provider_model_entries(
            &provider,
            &external_provider_backend_profile(&provider.id),
        );
        let ids = entries
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["included"]);
    }

    #[test]
    fn external_provider_model_listing_indexes_the_canonical_catalog_once() {
        use crate::codex_multirouter::catalog::take_catalog_row_visits;

        for size in [8, 512] {
            let models = (0..size)
                .map(|index| {
                    json!({
                        "model": format!("fixture-{index}"),
                        "displayName": "Fixture",
                        "enabled": index % 2 == 0
                    })
                })
                .collect::<Vec<_>>();
            let provider = Provider::with_id(
                "catalog-fixture".to_string(),
                "Catalog Fixture".to_string(),
                json!({"modelCatalog": {"models": models}}),
                None,
            );
            take_catalog_row_visits();
            let entries = super::external_provider_model_entries(
                &provider,
                &external_provider_backend_profile(&provider.id),
            );
            assert_eq!(take_catalog_row_visits(), size);
            assert_eq!(entries.len(), size / 2);
            assert_eq!(entries[0]["id"], "fixture-0");
            assert_eq!(entries[0]["displayName"], "Fixture");
        }
    }

    #[test]
    fn external_codex_router_model_listing_keeps_prefix_only_routes_after_model_routes() {
        let provider = Provider::with_id(
            "legacy-router".to_string(),
            "Legacy Router".to_string(),
            json!({
                "codexRouting": {
                    "routes": [
                        {
                            "id": "model-route",
                            "match": { "models": ["model-route"] }
                        },
                        {
                            "id": "prefix-route",
                            "match": { "prefixes": ["prefix-route-"] }
                        }
                    ]
                }
            }),
            None,
        );
        let mut profile = external_provider_backend_profile(&provider.id);
        profile.default_model = None;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let entries = super::external_codex_router_model_entries(&state, &provider, &profile)
            .expect("router model entries");
        let ids = entries
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert!(ids.contains(&"model-route"));
        assert!(ids.contains(&"prefix-route-"));
    }

    #[test]
    fn external_models_response_requires_current_reasoning_evidence() {
        for base_url in [
            "https://openrouter.ai/api/v1",
            "https://api.sublyx.org/v1",
            "https://vllm.local/v1",
            "https://api.deepseek.com/v1",
            "https://api.z.ai/api/paas/v4",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ] {
            let mut reasoning = external_models_reasoning_fixture();
            reasoning["evidenceScope"] = serde_json::to_value(
                crate::reasoning_capabilities::reasoning_evidence_scope(base_url, "wire-model")
                    .expect("current scope"),
            )
            .expect("serialize scope");
            let mut provider = Provider::with_id(
                "external-evidence".to_string(),
                "External Evidence".to_string(),
                json!({
                    "base_url": base_url,
                    "modelCatalog": {"models": [{
                        "model": "public-model",
                        "upstreamModel": "wire-model",
                        "reasoning": reasoning
                    }]}
                }),
                None,
            );
            let profile = external_provider_backend_profile(&provider.id);
            let current = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(
                current[0]["reasoning"]["defaultEffort"], "max",
                "{base_url}"
            );
            assert!(current[0]["reasoning"].get("evidenceScope").is_none());

            provider.settings_config["base_url"] = json!("https://different.example/v1");
            let moved = super::external_provider_model_entries(&provider, &profile);
            assert!(
                moved[0].get("reasoning").is_none(),
                "stale endpoint: {base_url}"
            );

            provider.settings_config["base_url"] = json!(base_url);
            provider.settings_config["modelCatalog"]["models"][0]["upstreamModel"] =
                json!("different-wire-model");
            let rebound = super::external_provider_model_entries(&provider, &profile);
            assert!(
                rebound[0].get("reasoning").is_none(),
                "stale wire: {base_url}"
            );

            provider.settings_config["modelCatalog"]["models"][0]["reasoning"]["source"] =
                json!("user");
            let explicit = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(explicit[0]["reasoning"]["defaultEffort"], "max");
        }
    }

    #[test]
    fn external_models_response_legacy_lists_keep_explicit_but_not_stale_reasoning() {
        for list_key in ["models", "modelList"] {
            let mut reasoning = external_models_reasoning_fixture();
            reasoning
                .as_object_mut()
                .expect("reasoning object")
                .remove("source");
            let mut provider = Provider::with_id(
                "legacy-list".to_string(),
                "Legacy List".to_string(),
                json!({"base_url": "https://openrouter.ai/api/v1"}),
                None,
            );
            provider.settings_config[list_key] = json!([{
                "id": "legacy-public-model", "upstreamModel": "wire-model", "reasoning": reasoning,
            }]);
            let mut profile = external_provider_backend_profile(&provider.id);
            profile.default_model = None;
            let explicit = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(
                explicit[0]["reasoning"]["defaultEffort"], "max",
                "{list_key}"
            );
            provider.settings_config[list_key][0]["reasoning"]["source"] = json!("detection");
            let automatic = super::external_provider_model_entries(&provider, &profile);
            assert!(automatic[0].get("reasoning").is_none(), "{list_key}");
            provider.settings_config["modelCatalog"] = json!({"models": []});
            let empty = super::external_provider_model_entries(&provider, &profile);
            assert!(empty.is_empty(), "{list_key}");
        }
    }

    #[test]
    fn external_models_response_uses_current_wire_provider_reasoning() {
        let mut reasoning = external_models_reasoning_fixture();
        reasoning["source"] = json!("user");
        let mut provider = Provider::with_id(
            "wire-provider".to_string(),
            "Wire Provider".to_string(),
            json!({
                "base_url": "https://api.sublyx.org/v1",
                "modelCatalog": {"models": [{
                    "id": "incorrect-secondary-id",
                    "model": "friendly-alias",
                    "upstreamModel": "gpt-5.4",
                    "reasoning": reasoning
                }]}
            }),
            None,
        );
        let profile = external_provider_backend_profile(&provider.id);
        let sublyx = super::external_provider_model_entries(&provider, &profile);
        assert_eq!(sublyx[0]["id"], "friendly-alias");
        assert_eq!(
            sublyx[0]["reasoning"]["supportedEfforts"],
            json!(["low", "high", "max"])
        );
        assert_eq!(sublyx[0]["reasoning"]["defaultEffort"], "max");
        assert_eq!(
            sublyx[0]["reasoning"]["upstream"]["effortMap"]["max"],
            "max"
        );
        provider.settings_config["base_url"] = json!("https://openrouter.ai/api/v1");
        let openrouter = super::external_provider_model_entries(&provider, &profile);
        assert_eq!(
            openrouter[0]["reasoning"]["supportedEfforts"],
            json!(["low", "high", "max"])
        );
        assert_eq!(openrouter[0]["reasoning"]["defaultEffort"], "max");
    }

    #[test]
    fn external_models_response_legacy_router_rejects_stale_and_excluded_catalog_evidence() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let mut provider = Provider::with_id(
            "legacy-router".to_string(),
            "Legacy Router".to_string(),
            json!({
                "base_url": "https://openrouter.ai/api/v1",
                "modelCatalog": {"models": [{
                    "model": "public-model", "reasoning": external_models_reasoning_fixture()
                }]},
                "codexRouting": {"enabled": true, "routes": [{
                    "id": "legacy", "match": {"models": ["public-model"]}
                }]}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save legacy router");
        let state = build_state(db.clone());
        let mut profile = external_provider_backend_profile(&provider.id);
        profile.backend_type = ExternalOpenAiApiBackendType::CodexRouterRoute;
        profile.default_model = None;
        let stale = external_openai_api_models_response(&state, &profile).expect("legacy models");
        assert!(stale["data"][0].get("reasoning").is_none());

        provider.settings_config["modelCatalog"]["models"][0]["enabled"] = json!(false);
        db.save_provider("codex", &provider)
            .expect("save excluded row");
        let excluded =
            external_openai_api_models_response(&state, &profile).expect("excluded models");
        assert_eq!(excluded["data"], json!([]));

        provider.settings_config["model_catalog"] =
            provider.settings_config["modelCatalog"].clone();
        provider.settings_config["modelCatalog"] = json!({"models": []});
        db.save_provider("codex", &provider)
            .expect("save empty canonical catalog");
        let empty = external_openai_api_models_response(&state, &profile).expect("empty models");
        assert_eq!(empty["data"], json!([]));
    }

    #[test]
    fn external_models_response_reads_provider_model_catalog_object() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-openai-backup".to_string(),
                "OpenAI Official Backup".to_string(),
                json!({
                    "base_url": "https://chatgpt.com/backend-api/codex",
                    "defaultModel": "gpt-5.4-mini",
                    "modelCatalog": {
                        "models": [
                            {
                                "model": "gpt-5.5",
                                "contextWindow": 272000,
                                "inputModalities": ["text", "image"],
                                "supportsParallelToolCalls": false,
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["low", "high", "xhigh", "max"],
                                    "defaultEffort": "max",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "string",
                                        "parameter": "reasoning_effort",
                                        "effortMap": {}
                                    },
                                    "codexUltraOrchestration": { "enabled": true },
                                    "source": "user",
                                    "providerKey": "REDACTED_PROVIDER",
                                    "outputFormat": "REDACTED_OUTPUT_FORMAT",
                                    "evidence": [{ "detail": "REDACTED_EVIDENCE" }]
                                },
                                "apiKey": "REDACTED_KEY",
                                "baseUrl": "https://redacted.example/v1"
                            },
                            { "model": "gpt-5.4" },
                            { "model": "gpt-5.4-mini" },
                            { "model": "gpt-5.3-codex-spark" },
                            {
                                "model": "malformed-capabilities",
                                "inputModalities": { "secret": "REDACTED_MODALITIES" },
                                "supportsParallelToolCalls": "REDACTED_PARALLEL",
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["ultra"],
                                    "defaultEffort": "ultra",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "string",
                                        "parameter": "reasoning_effort",
                                        "effortMap": { "ultra": "ultra" }
                                    }
                                }
                            },
                            {
                                "model": "text-only-explicit",
                                "supportsImage": false
                            }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("codex-openai-backup".to_string()),
                route_id: None,
                default_model: Some("gpt-5.4-mini".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"gpt-5.5"));
        assert!(ids.contains(&"gpt-5.4"));
        assert!(ids.contains(&"gpt-5.4-mini"));
        assert!(ids.contains(&"gpt-5.3-codex-spark"));

        let gpt55 = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("gpt-5.5"))
            .expect("gpt-5.5 model entry");
        assert_eq!(
            gpt55.get("context_window").and_then(|value| value.as_u64()),
            Some(272_000)
        );
        assert_eq!(
            gpt55
                .get("max_context_window")
                .and_then(|value| value.as_u64()),
            Some(272_000)
        );
        assert_eq!(gpt55["input_modalities"], json!(["text", "image"]));
        assert_eq!(gpt55["supports_parallel_tool_calls"], json!(false));
        assert_eq!(
            gpt55["reasoning"]["supportedEfforts"],
            json!(["low", "high", "xhigh", "max"])
        );
        assert_eq!(gpt55["reasoning"]["defaultEffort"], json!("max"));
        assert_eq!(
            gpt55["reasoning"]["codexUltraOrchestration"],
            json!({ "enabled": true })
        );
        assert_eq!(
            gpt55["reasoning"]["upstream"]["effortMap"]["max"],
            json!("max")
        );
        let malformed = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model["id"] == "malformed-capabilities")
            .expect("malformed-capability model remains in inventory");
        assert!(malformed.get("reasoning").is_none());
        assert!(malformed.get("input_modalities").is_none());
        assert!(malformed.get("supports_parallel_tool_calls").is_none());
        let text_only = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model["id"] == "text-only-explicit")
            .expect("text-only model entry");
        assert_eq!(text_only["supports_image"], json!(false));
        assert_eq!(text_only["supportsImage"], json!(false));
        assert!(!response.to_string().contains("REDACTED_"));
        assert!(!response.to_string().contains("https://redacted.example"));
    }

    #[test]
    fn external_models_response_reads_codex_router_model_catalog_context() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "deepseek-provider".to_string(),
                "DeepSeek".to_string(),
                json!({
                    "base_url": "https://api.deepseek.example/v1",
                    "auth": { "OPENAI_API_KEY": "secret" },
                    "modelCatalog": {
                        "models": [
                            {
                                "model": "deepseek-v4-flash",
                                "contextWindow": 1000000,
                                "inputModalities": ["text", "image"],
                                "supportsParallelToolCalls": false,
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["low", "high", "max"],
                                    "defaultEffort": "max",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "reasoning_object",
                                        "parameter": "reasoning.effort",
                                        "effortMap": {}
                                    },
                                    "outputFormat": "reasoning_content"
                                }
                            },
                            { "model": "deepseek-v4-pro", "contextWindow": 262144 }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save target provider");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "modelCatalog": {
                        "models": [{ "model": "stale-router-model", "contextWindow": 8192 }]
                    },
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "targetProviderId": "deepseek-provider",
                            "modelSelection": { "mode": "all" }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        for backend_type in [
            ExternalOpenAiApiBackendType::Provider,
            ExternalOpenAiApiBackendType::CodexRouterRoute,
        ] {
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("codex-router".to_string()),
                    route_id: None,
                    default_model: Some("deepseek-v4-flash".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db.clone());

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let data = response["data"].as_array().expect("data array");
            let deepseek = data
                .iter()
                .find(|model| {
                    model.get("id").and_then(|id| id.as_str()) == Some("deepseek-v4-flash")
                })
                .expect("deepseek entry");
            let deepseek_pro = data
                .iter()
                .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("deepseek-v4-pro"))
                .expect("deepseek pro entry");

            assert_eq!(
                deepseek
                    .get("context_window")
                    .and_then(|value| value.as_u64()),
                Some(1_000_000)
            );
            assert_eq!(
                deepseek_pro
                    .get("context_window")
                    .and_then(|value| value.as_u64()),
                Some(262_144)
            );
            assert_eq!(deepseek["input_modalities"], json!(["text", "image"]));
            assert_eq!(deepseek["supports_parallel_tool_calls"], json!(false));
            assert_eq!(
                deepseek["reasoning"]["supportedEfforts"],
                json!(["low", "high", "max"])
            );
            assert_eq!(
                deepseek["reasoning"]["upstream"]["parameter"],
                json!("reasoning.effort")
            );
            assert_eq!(
                deepseek["reasoning"]["outputFormat"],
                json!("reasoning_content")
            );
            assert!(data.iter().all(|model| {
                model.get("id").and_then(|id| id.as_str()) != Some("stale-router-model")
            }));
        }
    }

    #[test]
    fn external_models_response_uses_dynamic_managed_codex_oauth_catalog() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-official".to_string(),
                "OpenAI Official".to_string(),
                json!({
                    "defaultModel": "gpt-5.6-sol",
                    "modelCatalog": {
                        "models": [
                            { "model": "gpt-5.6-sol", "contextWindow": 372000 },
                            { "model": "gpt-5.6-terra", "contextWindow": 372000 }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("codex-official".to_string()),
                route_id: None,
                default_model: Some("gpt-5.6-sol".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"gpt-5.6-sol"));
        assert!(ids.contains(&"gpt-5.6-terra"));
        assert!(!ids.contains(&"gpt-5.5"));
        assert!(!ids.contains(&"gpt-5.3-codex-spark"));
    }

    #[test]
    /// External API 临时物化官方 OAuth provider 时必须保留动态目录，不能覆盖回旧模型名单。
    fn external_codex_official_oauth_provider_preserves_dynamic_catalog() {
        let provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "defaultModel": "gpt-5.6-sol",
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.6-sol", "contextWindow": 372000 }]
                }
            }),
            None,
        );
        let expected_settings = provider.settings_config.clone();

        let synthetic = build_external_codex_official_oauth_provider(provider);

        assert_eq!(synthetic.settings_config, expected_settings);
        assert_eq!(
            synthetic
                .meta
                .and_then(|meta| meta.provider_type)
                .as_deref(),
            Some("codex_oauth")
        );
    }

    #[test]
    /// 内置 Image Gen 的模型名是 `gpt-image-*`，旧 router 可能只把 official route
    /// 写成 `gpt-5.x` 文本匹配；图片请求仍应能找到 official OAuth route，且不能继承
    /// 文本 route 的 upstreamModel 覆盖。
    fn image_generation_resolves_managed_official_route_without_text_model_override() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.5" },
                        { "model": "deepseek-v4-flash" }
                    ]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example/v1",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" },
                                "upstreamModel": "deepseek-chat"
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["gpt-5.5"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "gpt-5.5"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider")
        .expect("managed official route");

        assert_eq!(
            resolved
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            crate::proxy::providers::codex_route_persistent_provider(&resolved),
            ("codex-router", "OpenAI Multi-Model Router")
        );
        assert!(
            resolved
                .settings_config
                .get("codexResolvedUpstreamModelOverride")
                .is_none(),
            "Images API must keep its gpt-image model instead of inheriting the text route model"
        );
    }

    #[test]
    /// 当图片模型没有命中任何显式 route 时，不能让 defaultRouteId 把图片请求发到
    /// DeepSeek/Qwen 这类文本 provider；应继续按 route 身份寻找 official OAuth 通道。
    fn image_generation_uses_official_identity_instead_of_nonofficial_default_route() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "deepseek-v4-flash" },
                        { "model": "codex-auto-review" }
                    ]
                },
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "deepseek",
                    "routes": [
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example/v1",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" },
                                "upstreamModel": "deepseek-chat"
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["codex-auto-review"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "codex-auto-review"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider")
        .expect("official identity route");

        assert_eq!(
            resolved
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            resolved
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(|value| value.as_str()),
            Some("official")
        );
        assert!(!resolved.settings_config["codexResolvedRouteMatched"]
            .as_bool()
            .unwrap_or(true));
    }

    #[test]
    /// 用户明确把某个图片模型路由到第三方 Images API 时，这属于显式配置，
    /// 图片兜底逻辑必须退出并让通用 forwarder 按该 route 正常转发。
    fn image_generation_preserves_explicit_nonofficial_image_route() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "official",
                    "routes": [
                        {
                            "id": "image-api",
                            "label": "Image API",
                            "match": { "models": ["gpt-image-1"] },
                            "upstream": {
                                "baseUrl": "https://images.example/v1",
                                "apiFormat": "openai_responses",
                                "auth": { "source": "provider_config" }
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["gpt-5.5"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "gpt-5.5"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider");

        assert!(
            resolved.is_none(),
            "explicit non-official image routes must remain owned by the normal router"
        );
    }

    #[tokio::test]
    async fn unsupported_responses_backend_returns_openai_style_error() {
        let response = external_openai_api_unsupported_response(
            "/v1/responses is not available for this backend.",
            "backend",
        );

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let value: Value = serde_json::from_slice(&body).expect("json body");

        assert_eq!(value["error"]["type"], "invalid_request_error");
        assert_eq!(
            value["error"]["code"],
            "external_openai_api_unsupported_backend"
        );
        assert_eq!(value["error"]["param"], "backend");
    }

    #[test]
    fn external_codex_router_route_id_matches_resolved_route_metadata() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" }
                            }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("deepseek".to_string()),
            default_model: Some("deepseek-v4-flash".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_target(
            &state,
            &json!({ "model": "deepseek-v4-flash" }),
            &profile,
        )
        .expect("resolve")
        .expect("route provider");

        assert_eq!(
            resolved
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(|value| value.as_str()),
            Some("deepseek")
        );
    }

    #[test]
    fn external_v2_raw_route_id_uses_compiler_and_latest_target_provider() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "defaultRouteId": "qwen",
                        "routes": [{
                            "id": "qwen",
                            "label": "Qwen",
                            "enabled": true,
                            "targetProviderId": "qwen-target",
                            "modelSelection": {"mode": "all"},
                            "authPolicy": {"source": "provider_config"}
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut target = Provider::with_id(
            "qwen-target".to_string(),
            "Qwen Target".to_string(),
            json!({
                "base_url": "https://qwen-latest.example/v1",
                "modelCatalog": {"models": [{"model": "qwen3.8"}]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target).expect("save target");
        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::CodexRouterRoute,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("qwen".to_string()),
            default_model: Some("qwen3.8".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_raw_target(&state, &json!({}), &profile)
            .expect("resolve")
            .expect("compiled v2 route");

        assert_eq!(resolved.settings_config["codexResolvedRouteId"], "qwen");
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://qwen-latest.example/v1"
        );
        assert!(resolved
            .settings_config
            .get("codexRoutingDependencyFingerprint")
            .and_then(Value::as_str)
            .is_some());
        assert!(resolved
            .settings_config
            .get("codexResolvedUpstreamModelOverride")
            .is_none());
        assert!(!should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));
    }

    #[test]
    fn external_codex_router_target_provider_reuses_provider_config() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "targetProviderId": "codex-deepseek",
                            "match": { "models": ["deepseek-v4-flash"] }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut target = Provider::with_id(
            "codex-deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "base_url": "https://api.deepseek.com",
                "auth": { "OPENAI_API_KEY": "sk-target" },
                "model": "deepseek-chat"
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target).expect("save target");

        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("deepseek".to_string()),
            default_model: Some("deepseek-v4-flash".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_target(
            &state,
            &json!({ "model": "deepseek-v4-flash" }),
            &profile,
        )
        .expect("resolve")
        .expect("route provider");

        assert_eq!(
            resolved.settings_config["base_url"],
            "https://api.deepseek.com"
        );
        assert_eq!(resolved.settings_config["model"], "deepseek-chat");
        assert!(should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));
    }

    fn external_provider_backend_profile(provider_id: &str) -> ExternalOpenAiApiProfile {
        ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some(provider_id.to_string()),
            route_id: None,
            default_model: Some("gpt-test".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        }
    }

    #[test]
    fn external_provider_backend_resolves_codex_router_before_protocol_selection() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "defaultRouteId": "official",
                        "routes": [
                            {
                                "id": "official",
                                "targetProviderId": "codex-official",
                                "match": { "prefixes": ["gpt-"] },
                                "upstream": {
                                    "apiFormat": "openai_responses",
                                    "auth": { "source": "managed_codex_oauth" }
                                }
                            },
                            {
                                "id": "local-chat",
                                "targetProviderId": "codex-local-chat",
                                "match": { "models": ["qwen-test"] },
                                "upstream": {
                                    "apiFormat": "openai_chat",
                                    "auth": { "source": "provider_config" }
                                }
                            }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut official_target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {} }),
            None,
        );
        official_target.category = Some("official".to_string());
        db.save_provider("codex", &official_target)
            .expect("save official target");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-local-chat".to_string(),
                "Local Chat".to_string(),
                json!({ "base_url": "https://chat.example.invalid/v1" }),
                None,
            ),
        )
        .expect("save chat target");
        let state = build_state(db);
        let profile = external_provider_backend_profile("codex-router");

        let official = super::resolve_external_openai_compatible_provider(
            &state,
            &json!({ "model": "gpt-test" }),
            &profile,
        )
        .expect("resolve official")
        .expect("official provider");
        assert!(official.is_codex_oauth());
        assert_eq!(official.settings_config["codexResolvedRouteId"], "official");

        let local_chat = super::resolve_external_openai_compatible_provider(
            &state,
            &json!({ "model": "qwen-test" }),
            &profile,
        )
        .expect("resolve local chat")
        .expect("local chat provider");
        assert!(!local_chat.is_codex_oauth());
        assert_eq!(
            local_chat.settings_config["codexResolvedRouteId"],
            "local-chat"
        );
        assert!(should_convert_codex_responses_to_chat(
            &local_chat,
            "/v1/responses"
        ));
    }

    #[test]
    fn external_provider_backend_v2_resolves_current_target_and_preserves_empty_catalog() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "modelCatalog": {"models": [{"model": "stale-router-model"}]},
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "defaultRouteId": "target-route",
                        "routes": [{
                            "id": "target-route",
                            "enabled": true,
                            "targetProviderId": "target",
                            "modelSelection": {"mode": "all"},
                            "authPolicy": {"source": "provider_config"}
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save v2 router");
        let mut target = Provider::with_id(
            "target".to_string(),
            "Target".to_string(),
            json!({
                "base_url": "https://chat.example.invalid/v1",
                "modelCatalog": {"models": [{"model": "qwen-test"}]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target)
            .expect("save chat target");
        let state = build_state(db.clone());
        let profile = external_provider_backend_profile("codex-router");
        let body = json!({"model": "qwen-test"});
        let resolved = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("resolve v2 chat")
            .expect("compiled target");
        assert_eq!(
            resolved.settings_config["codexResolvedRouteId"],
            "target-route"
        );
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://chat.example.invalid/v1"
        );
        assert!(should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));

        target.settings_config["base_url"] = json!("https://responses.example.invalid/v1");
        target.meta.as_mut().expect("target metadata").api_format =
            Some("openai_responses".to_string());
        db.save_provider("codex", &target).expect("update target");
        let refreshed = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("resolve updated v2 target")
            .expect("updated target");
        assert_eq!(
            refreshed.settings_config["base_url"],
            "https://responses.example.invalid/v1"
        );
        assert!(!should_convert_codex_responses_to_chat(
            &refreshed,
            "/v1/responses"
        ));

        target.settings_config["modelCatalog"] = json!({"models": []});
        target.settings_config["model_catalog"] = json!({"models": [{"model": "qwen-test"}]});
        db.save_provider("codex", &target)
            .expect("exclude all models");
        let empty = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("an authoritative empty target remains a valid empty catalog");
        assert!(
            empty.is_none(),
            "an authoritative empty target must not fall back to the router shell or legacy catalog"
        );
    }

    #[test]
    fn external_provider_backend_preserves_non_router_and_disabled_router() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let state = build_state(db.clone());
        for routing in [json!(null), json!({"enabled": false, "routes": []})] {
            let provider = Provider::with_id(
                "plain-provider".to_string(),
                "Plain Provider".to_string(),
                json!({"base_url": "https://plain.example.invalid/v1", "codexRouting": routing}),
                None,
            );
            db.save_provider("codex", &provider).expect("save provider");
            let resolved = super::resolve_external_openai_compatible_provider(
                &state,
                &json!({"model": "model-test"}),
                &external_provider_backend_profile("plain-provider"),
            )
            .expect("resolve plain provider")
            .expect("plain provider");
            assert_eq!(resolved.id, provider.id);
            assert_eq!(resolved.settings_config, provider.settings_config);
        }
    }

    async fn transformed_stream_log_fixture() -> (Arc<Database>, ProxyState, RequestContext) {
        let db = Arc::new(Database::memory().unwrap());
        let provider = Provider::with_id(
            "transformed-stream-provider".to_string(),
            "Stream fixture".to_string(),
            json!({}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        let state = build_state(db.clone());
        let mut context = RequestContext::new_with_provider(
            &state,
            &json!({"model": "stream-alias"}),
            &HeaderMap::new(),
            AppType::Codex,
            "transformed-stream-test",
            "codex",
            provider,
        )
        .await
        .unwrap();
        context.outbound_model = Some("stream-outbound".to_string());
        context.app_config.auto_failover_enabled = true;
        context.app_config.streaming_first_byte_timeout = 1;
        context.app_config.streaming_idle_timeout = 2;
        (db, state, context)
    }

    #[tokio::test(start_paused = true)]
    async fn transformed_codex_handlers_dispatch_capacity_retry_before_client_idle_timeout() {
        use crate::proxy::{
            hyper_client::ProxyResponse, providers::streaming_retry::StreamReconnector,
        };
        use std::{sync::Mutex, time::Duration};
        use tokio::time::{sleep, timeout, Instant};

        let failure = Bytes::from_static(
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"gateway_concurrency_limit\",\"message\":\"fixture gateway is busy\"}}\n\n",
        );
        for (protocol, replay) in [
            (
                "chat",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered-output\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            ),
            (
                "anthropic",
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture-message\",\"model\":\"stream-outbound\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered-output\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ),
            ),
        ] {
            let (_, state, mut ctx) = transformed_stream_log_fixture().await;
            ctx.app_config.capacity_retry_enabled = true;
            ctx.app_config.streaming_first_byte_timeout = 60;
            ctx.app_config.streaming_idle_timeout = 60;
            let started = Instant::now();
            let failed_at = Duration::from_secs(20);
            let deadline = Duration::from_secs(240);
            let mut headers = HeaderMap::new();
            headers.insert("content-type", HeaderValue::from_static("text/event-stream"));
            let initial = {
                let failure = failure.clone();
                futures::stream::once(async move {
                    sleep(failed_at).await;
                    Ok(failure)
                })
            };
            let dispatches = Arc::new(Mutex::new(Vec::new()));
            let record_dispatch = dispatches.clone();
            let replay_headers = headers.clone();
            let reconnector = StreamReconnector::new(
                Box::new(move || {
                    record_dispatch.lock().unwrap().push(started.elapsed());
                    let headers = replay_headers.clone();
                    Box::pin(async move {
                        Ok(ProxyResponse::buffered(StatusCode::OK, headers, Bytes::from_static(replay.as_bytes())))
                    })
                }),
                Duration::from_secs(10),
            )
            .with_capacity_retry(true);
            let upstream = super::CodexTransformUpstream {
                response: ProxyResponse::streamed(StatusCode::OK, headers, initial),
                stream_reconnect: Some(reconnector),
            };
            let response = if protocol == "chat" {
                super::handle_codex_chat_to_responses_transform(
                    upstream,
                    super::CodexChatToResponsesTransformContext {
                        ctx: &ctx,
                        state: &state,
                        is_stream: true,
                        is_compaction: false,
                        connection_guard: None,
                        tool_context: Default::default(),
                        http_recovery: None,
                    },
                )
                .await
            } else {
                super::handle_codex_anthropic_to_responses_transform(
                    upstream, &ctx, &state, true, None, Default::default(), None,
                )
                .await
            }
            .unwrap();

            // Poll the real client body: only downstream Responses events, not
            // the proxy's comment keepalives, reset its useful idle window.
            let body = timeout(deadline, response.into_body().collect())
                .await
                .unwrap_or_else(|_| panic!("{protocol} retry missed the dispatch deadline"))
                .unwrap()
                .to_bytes();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(body.contains("event: response.completed"), "{protocol}: {body}");
            assert!(body.contains("recovered-output"), "{protocol}: {body}");
            let dispatches = dispatches.lock().unwrap();
            assert_eq!(dispatches.len(), 1, "{protocol}: {dispatches:?}");
            assert!(
                dispatches[0] > failed_at && dispatches[0] < deadline,
                "{protocol}: {dispatches:?}"
            );
        }
    }

    fn transformed_usage_chunk() -> Bytes {
        Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"transformed-fixture\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n")
    }

    async fn transformed_stream_log(db: &Database) -> Option<(u16, Option<String>, u32, String)> {
        for _ in 0..100 {
            let row = {
                let connection = db.conn.lock().unwrap();
                connection.query_row(
                    "SELECT status_code, error_message, output_tokens, model FROM proxy_request_logs WHERE provider_id='transformed-stream-provider'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                ).ok()
            };
            if row.is_some() {
                return row;
            }
            tokio::task::yield_now().await;
        }
        None
    }

    #[tokio::test(start_paused = true)]
    async fn transformed_stream_log_preserves_failures_with_and_without_usage() {
        for (with_usage, timeout, original_status, expected_status) in [
            (true, false, StatusCode::OK, 502),
            (false, false, StatusCode::OK, 502),
            (true, true, StatusCode::OK, 504),
            (false, true, StatusCode::OK, 504),
            (true, false, StatusCode::SERVICE_UNAVAILABLE, 503),
        ] {
            let (db, state, context) = transformed_stream_log_fixture().await;
            let head = futures::stream::iter(with_usage.then(|| Ok(transformed_usage_chunk())));
            let tail: futures::stream::BoxStream<'static, Result<Bytes, std::io::Error>> =
                if timeout {
                    futures::stream::pending().boxed()
                } else {
                    futures::stream::iter(vec![Err(std::io::Error::other(
                        "private-transport-detail",
                    ))])
                    .boxed()
                };
            // Exercise the production transformed Codex/Anthropic response builder,
            // not just the generic/native collector constructor.
            let response = super::build_codex_anthropic_sse_response(
                head.chain(tail),
                &context,
                &state,
                original_status,
                None,
            )
            .unwrap();
            assert!(response.into_body().collect().await.is_err());
            let (status, error, output_tokens, model) = transformed_stream_log(&db)
                .await
                .expect("failed transformed streams must log even without usage");
            assert_eq!(
                status, expected_status,
                "with_usage={with_usage}, timeout={timeout}"
            );
            let expected_error = if timeout {
                if with_usage {
                    "stream idle timeout"
                } else {
                    "stream first-byte timeout"
                }
            } else {
                "stream transport failure"
            };
            assert_eq!(error.as_deref(), Some(expected_error));
            assert_eq!(output_tokens, if with_usage { 5 } else { 0 });
            assert_eq!(model, "stream-outbound");
        }
    }

    #[tokio::test]
    async fn transformed_stream_log_preserves_success_and_skips_missing_usage() {
        for with_usage in [true, false] {
            let (db, state, context) = transformed_stream_log_fixture().await;
            let stream = futures::stream::iter(with_usage.then(|| Ok(transformed_usage_chunk())));
            let response = super::build_codex_anthropic_sse_response(
                stream,
                &context,
                &state,
                StatusCode::OK,
                None,
            )
            .unwrap();
            response.into_body().collect().await.unwrap();
            let row = transformed_stream_log(&db).await;
            if with_usage {
                assert_eq!(row, Some((200, None, 5, "stream-outbound".to_string())));
            } else {
                assert!(
                    row.is_none(),
                    "clean transformed streams without usage remain unlogged"
                );
            }
        }
    }

    fn build_state(db: Arc<Database>) -> ProxyState {
        ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        }
    }
}
