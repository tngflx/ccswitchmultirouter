//! Bounded multimodel orchestration runtime.
//!
//! Profiles are deliberately implemented above the normal provider forwarding
//! stack. Every internal call still uses `RequestContext`, the configured
//! provider adapter, auth injection, retries, and response decoding. The
//! runtime only owns the small planner -> worker -> verifier loop and the
//! protocol-shaped response returned to the client.

use super::{
    handler_context::RequestContext,
    providers::{
        codex_terminal::{self, usage_limit_facts, UsageLimitPeriod},
        streaming_retry,
    },
    response_processor::read_decoded_body,
    server::ProxyState,
    sse::{strip_sse_field, SseBlocks},
    ProxyError,
};
use crate::{
    app_config::AppType,
    database::Database,
    error::AppError,
    orchestration::{Event, ModelApp, ModelRef, Profile, Route, Run, Settings},
    proxy::forwarder::ClientRequestBodyBytes,
    proxy::providers::openai_compat,
};
use axum::{
    body::Body,
    http::{header, Extensions, HeaderMap, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::Notify;

// SQLite owns the cancellation decision. The active run keeps only a wakeup
// target so it can stop waiting on a role without polling the database.
static ACTIVE_RUN_WAKEUPS: Lazy<Mutex<HashMap<String, Arc<Notify>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn active_run_wakeups() -> MutexGuard<'static, HashMap<String, Arc<Notify>>> {
    ACTIVE_RUN_WAKEUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

struct ActiveRunCancellation {
    run_id: String,
    wakeup: Arc<Notify>,
}

impl ActiveRunCancellation {
    fn register(run_id: &str) -> Self {
        let wakeup = Arc::new(Notify::new());
        active_run_wakeups().insert(run_id.to_string(), Arc::clone(&wakeup));
        Self {
            run_id: run_id.to_string(),
            wakeup,
        }
    }

    async fn wait_for<T>(
        &self,
        work: impl Future<Output = Result<T, ProxyError>>,
    ) -> Result<T, ProxyError> {
        tokio::select! {
            biased;
            _ = self.wakeup.notified() => Err(profile_cancelled_error()),
            response = work => response,
        }
    }
}

impl Drop for ActiveRunCancellation {
    fn drop(&mut self) {
        active_run_wakeups().remove(&self.run_id);
    }
}

pub(crate) fn request_cancel(db: &Database, run_id: &str) -> Result<bool, AppError> {
    let wakeup = active_run_wakeups().get(run_id).cloned();
    let Some(wakeup) = wakeup else {
        return Ok(false);
    };
    let accepted = db.request_orchestration_run_cancellation(run_id)?;
    if accepted {
        wakeup.notify_one();
    }
    Ok(accepted)
}

pub(crate) fn provider_for_role(
    state: &ProxyState,
    role: &ModelRef,
) -> Result<crate::provider::Provider, ProxyError> {
    let provider = state
        .db
        .get_provider_by_id(&role.provider_id, role.app_type.as_str())
        .map_err(|error| ProxyError::DatabaseError(error.to_string()))?
        .ok_or_else(|| {
            ProxyError::ConfigError(format!(
                "Orchestration provider '{}' was not found for {}",
                role.provider_id,
                role.app_type.as_str()
            ))
        })?;
    crate::orchestration::validate_role_provider(role, &provider)
        .map_err(ProxyError::ConfigError)?;
    Ok(provider)
}

/// Resolve a request once. This is shared by the handlers so a profile alias
/// can run the engine while a role alias can be rewritten to its real model
/// before the normal direct handler continues.
pub(crate) fn resolve_route(
    settings: &Settings,
    app_type: &str,
    model: &str,
) -> Result<Option<Route>, ProxyError> {
    // Claude Desktop has its own app identifier in the provider store, but it
    // speaks the same Messages protocol as Claude Code/API clients.
    let route_app_type = if app_type == "claude-desktop" {
        "claude"
    } else {
        app_type
    };
    settings
        .resolve(route_app_type, model)
        .map_err(ProxyError::ConfigError)
}

#[derive(Clone, Copy)]
pub(crate) struct ClientRequest<'a> {
    pub body: &'a Value,
    pub headers: &'a HeaderMap,
    pub app: &'a AppType,
    pub app_type: &'static str,
    pub endpoint: &'a str,
    pub is_stream: bool,
}

pub(crate) async fn run_profile(
    state: &ProxyState,
    profile: Profile,
    request: ClientRequest<'_>,
) -> Result<Response, ProxyError> {
    let outer_protocol = protocol_for_app(request.app).ok_or_else(|| {
        ProxyError::ConfigError(format!(
            "Orchestration is not supported for {}",
            request.app_type
        ))
    })?;
    let session_id =
        crate::proxy::extract_session_id(request.headers, request.body, request.app_type)
            .session_id;
    let mut run = Run {
        id: format!("orch-{}", uuid::Uuid::new_v4()),
        profile_id: profile.id.clone(),
        app_type: request.app_type.to_string(),
        session_id,
        status: "running".to_string(),
        started_at: chrono::Utc::now().timestamp(),
        finished_at: None,
        events: Vec::new(),
    };
    let cancellation = ActiveRunCancellation::register(&run.id);
    persist_run(&state.db, &run)?;
    let response = cancellation
        .wait_for(Box::pin(execute_profile_request(
            state,
            &profile,
            request,
            outer_protocol,
            &mut run,
        )))
        .await;
    finish_profile_run(&state.db, &mut run, response)
}

async fn execute_profile_request(
    state: &ProxyState,
    profile: &Profile,
    request: ClientRequest<'_>,
    outer_protocol: ModelApp,
    run: &mut Run,
) -> Result<Response, ProxyError> {
    let ClientRequest {
        body: original_body,
        headers,
        app: outer_app,
        endpoint,
        is_stream,
        ..
    } = request;
    let has_tools = request_has_tools(original_body);
    let same_protocol_worker = profile.worker.app_type == outer_protocol;
    if has_tools && !same_protocol_worker {
        record_stage(state, run, "tool_request_fallback", Some("worker"))?;
        let fallback = Box::pin(bounded_fallback(
            state,
            profile,
            request,
            "Tool-bearing orchestration requests require the worker and client to use the same protocol",
        ))
        .await;
        run.status = if fallback.is_ok() {
            "fallback".to_string()
        } else {
            "failed".to_string()
        };
        return fallback;
    }

    let result = Box::pin(tokio::time::timeout(
        Duration::from_secs(profile.budget.timeout_seconds),
        execute_profile(state, profile, original_body, headers, outer_protocol, run),
    ))
    .await;

    match result {
        Ok(Ok(answer)) => {
            run.status = if matches!(answer, ProfileAnswer::ToolCall(_)) {
                "tool_pending".to_string()
            } else {
                "verified".to_string()
            };
            let picker_model = profile.picker_model();
            let model = original_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&picker_model);
            let response = match answer {
                ProfileAnswer::Text(answer) => {
                    build_client_response(outer_app, endpoint, is_stream, model, &answer)
                }
                ProfileAnswer::ToolCall(value) => {
                    build_client_tool_response(outer_app, endpoint, is_stream, model, value)
                }
            };
            if response.is_err() {
                run.status = "failed".to_string();
            }
            response
        }
        Ok(Err(failure)) => {
            let response = Box::pin(finish_profile_failure(
                failure,
                &profile.failure_fallback,
                || async {
                    record_stage(state, run, "direct_fallback_started", Some("worker"))?;
                    bounded_fallback(
                        state,
                        profile,
                        request,
                        "A bounded orchestration stage did not finish",
                    )
                    .await
                },
            ))
            .await;
            run.status = if response.is_ok() {
                "fallback"
            } else {
                "failed"
            }
            .to_string();
            response
        }
        Err(_) => {
            // Dropping the bounded profile future can leave a role in flight.
            run.status = "failed".to_string();
            Err(ProxyError::ResponsePending(
                "The orchestration budget expired before the current role returned a final result"
                    .to_string(),
            ))
        }
    }
}

fn finish_profile_run<T>(
    db: &Database,
    run: &mut Run,
    response: Result<T, ProxyError>,
) -> Result<T, ProxyError> {
    if run.status == "running" {
        run.status = "failed".to_string();
    }
    run.finished_at = Some(chrono::Utc::now().timestamp());
    match persist_run(db, run) {
        Ok(status) => {
            run.status = status;
            // Cancellation can win even after the role returned its result.
            if run.status == "cancelled" {
                Err(profile_cancelled_error())
            } else {
                response
            }
        }
        // Preserve typed upstream failures even when their trace can't be written.
        Err(error) => response.and(Err(error)),
    }
}

struct ProfileFailure {
    error: ProxyError,
    allow_direct: bool,
}

impl From<ProxyError> for ProfileFailure {
    fn from(error: ProxyError) -> Self {
        let allow_direct = match &error {
            // These errors prove this role was not dispatched.
            ProxyError::NoAvailableProvider | ProxyError::AllProvidersCircuitOpen => true,
            ProxyError::UpstreamError {
                status,
                body: Some(body),
            } => {
                let payload = codex_terminal::terminal_error_payload(body);
                codex_terminal::http_error_status_is_retryable(*status)
                    && !codex_terminal::terminal_excludes_manual_continuation("error", &payload)
                    && codex_terminal::terminal_error_code("error", &payload).is_none()
                    && (codex_terminal::explicit_retry_decision(&payload) == Some(true)
                        || StatusCode::from_u16(*status).is_ok_and(|status| {
                            streaming_retry::is_capacity_error_response(status, Some(body))
                        }))
            }
            _ => false,
        };
        Self {
            error,
            allow_direct,
        }
    }
}

impl ProfileFailure {
    fn verifier_rejected(reason: &'static str) -> Self {
        Self {
            error: ProxyError::InvalidRequest(reason.to_string()),
            // This local decision is made after all role calls returned.
            allow_direct: true,
        }
    }
}

async fn finish_profile_failure<T, F>(
    failure: ProfileFailure,
    fallback_policy: &str,
    direct: impl FnOnce() -> F,
) -> Result<T, ProxyError>
where
    F: std::future::Future<Output = Result<T, ProxyError>>,
{
    if fallback_policy == "direct" && failure.allow_direct {
        direct().await
    } else {
        Err(failure.error)
    }
}

async fn execute_profile(
    state: &ProxyState,
    profile: &Profile,
    original_body: &Value,
    headers: &HeaderMap,
    outer_protocol: ModelApp,
    run: &mut Run,
) -> Result<ProfileAnswer, ProfileFailure> {
    let task = extract_task_text(original_body);
    if task.is_empty() {
        return Err(ProxyError::InvalidRequest(
            "Orchestration requires a textual user request".to_string(),
        )
        .into());
    }

    record_stage(state, run, "planner_started", Some("orchestrator"))?;
    let planner_prompt = format!(
        "You are the orchestration mastermind. Analyze the user's task below and produce a \
         concise, actionable work plan for another model. Include: objective, ordered steps, \
         acceptance criteria, risks, and what must be verified. Do not claim that work was \
         completed.\n\nUser task:\n{task}"
    );
    let plan = call_role(
        state,
        &profile.orchestrator,
        &planner_prompt,
        headers,
        profile.budget.max_output_tokens,
    )
    .await?;
    record_stage(state, run, "planner_completed", Some("orchestrator"))?;

    let mut answer = String::new();
    let mut verifier_feedback = String::new();
    for (worker_calls, round) in (0..profile.budget.max_rounds).enumerate() {
        if worker_calls as u32 >= profile.budget.max_worker_calls {
            break;
        }
        record_stage(
            state,
            run,
            &format!("worker_started_round_{}", round + 1),
            Some("worker"),
        )?;
        let worker_prompt = format!(
            "You are the execution model. Complete the user's task using the orchestrator's \
             plan. Return the best final answer or patch-ready result, be explicit about \
             limitations, and do not invent verification.\n\nUser task:\n{task}\n\n\
             Orchestrator plan:\n{plan}\n\nWorker guidance:\n{}\n\nVerifier feedback from \
             the previous round:\n{}",
            profile.worker_guidance,
            if verifier_feedback.is_empty() {
                "none"
            } else {
                &verifier_feedback
            }
        );
        if request_has_tools(original_body) {
            let worker_body = worker_request_body(
                profile,
                original_body,
                &worker_prompt,
                profile.budget.max_output_tokens,
                outer_protocol,
            )?;
            let worker_value =
                call_role_value(state, &profile.worker, worker_body, headers).await?;
            if has_tool_calls(profile.worker.app_type, &worker_value) {
                record_stage(
                    state,
                    run,
                    &format!("worker_tool_call_round_{}", round + 1),
                    Some("worker"),
                )?;
                return Ok(ProfileAnswer::ToolCall(normalize_worker_value(
                    original_body,
                    worker_value,
                )));
            }
            answer =
                extract_response_text(profile.worker.app_type, &worker_value).ok_or_else(|| {
                    ProxyError::TransformError(
                        "Orchestration worker returned no textual answer".to_string(),
                    )
                })?;
        } else {
            answer = call_role(
                state,
                &profile.worker,
                &worker_prompt,
                headers,
                profile.budget.max_output_tokens,
            )
            .await?;
        }
        record_stage(
            state,
            run,
            &format!("worker_completed_round_{}", round + 1),
            Some("worker"),
        )?;

        let Some(verifier) = &profile.verifier else {
            return Ok(ProfileAnswer::Text(answer));
        };
        record_stage(state, run, "verifier_started", Some("verifier"))?;
        let verifier_prompt = format!(
            "Review the execution result against the user task and plan. Start your response \
             with exactly PASS if it is acceptable; otherwise start with FAIL and give concrete \
             corrections for the next worker round.\n\nTask:\n{task}\n\nPlan:\n{plan}\n\n\
             Execution result:\n{answer}"
        );
        let verdict = call_role(
            state,
            verifier,
            &verifier_prompt,
            headers,
            profile.budget.max_output_tokens,
        )
        .await?;
        record_stage(state, run, "verifier_completed", Some("verifier"))?;
        if verifier_accepts(&verdict) {
            return Ok(ProfileAnswer::Text(answer));
        }
        verifier_feedback = verdict;
    }

    if answer.is_empty() {
        Err(ProfileFailure::verifier_rejected(
            "Orchestration exhausted its worker budget without a result",
        ))
    } else {
        Err(ProfileFailure::verifier_rejected(
            "Verifier did not approve the bounded worker result",
        ))
    }
}

#[derive(Debug)]
enum ProfileAnswer {
    Text(String),
    ToolCall(Value),
}

async fn fail_or_direct_fallback(
    state: &ProxyState,
    profile: &Profile,
    request: ClientRequest<'_>,
    reason: &str,
) -> Result<Response, ProxyError> {
    let ClientRequest {
        body: original_body,
        headers,
        app: outer_app,
        endpoint,
        is_stream,
        ..
    } = request;
    if profile.failure_fallback != "direct" {
        return Err(ProxyError::InvalidRequest(format!(
            "Orchestration failed: {reason}"
        )));
    }
    let task = extract_task_text(original_body);
    let prompt = format!(
        "Complete this user task directly. The orchestration layer could not safely finish \
         ({reason}). Give the best truthful result and state any uncertainty.\n\n{task}"
    );
    let answer = call_role(
        state,
        &profile.worker,
        &prompt,
        headers,
        profile.budget.max_output_tokens,
    )
    .await?;
    build_client_response(
        outer_app,
        endpoint,
        is_stream,
        original_body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&profile.worker.model),
        &answer,
    )
}

async fn bounded_fallback(
    state: &ProxyState,
    profile: &Profile,
    request: ClientRequest<'_>,
    reason: &str,
) -> Result<Response, ProxyError> {
    tokio::time::timeout(
        Duration::from_secs(profile.budget.timeout_seconds),
        fail_or_direct_fallback(state, profile, request, reason),
    )
    .await
    .map_err(|_| {
        ProxyError::ResponsePending(
            "The direct fallback budget expired before the worker returned a final result"
                .to_string(),
        )
    })?
}

fn persist_run(db: &Database, run: &Run) -> Result<String, ProxyError> {
    db.save_orchestration_run(run)
        .map_err(|error| ProxyError::DatabaseError(error.to_string()))
}

fn record_stage(
    state: &ProxyState,
    run: &mut Run,
    stage: &str,
    role: Option<&str>,
) -> Result<(), ProxyError> {
    run.events.push(Event {
        stage: stage.to_string(),
        at: chrono::Utc::now().timestamp(),
        role: role.map(str::to_string),
        input_tokens: None,
        output_tokens: None,
    });
    if persist_run(&state.db, run)? == "cancellation_requested" {
        return Err(profile_cancelled_error());
    }
    Ok(())
}

fn profile_cancelled_error() -> ProxyError {
    cancelled_role_error(
        StatusCode::BAD_REQUEST,
        "Orchestration cancelled by the client",
    )
}

async fn call_role(
    state: &ProxyState,
    role: &ModelRef,
    prompt: &str,
    original_headers: &HeaderMap,
    max_output_tokens: u64,
) -> Result<String, ProxyError> {
    let body = role_request_body(role, prompt, max_output_tokens);
    let value = call_role_value(state, role, body, original_headers).await?;
    extract_response_text(role.app_type, &value).ok_or_else(|| {
        ProxyError::TransformError("Orchestration model returned no textual answer".to_string())
    })
}

async fn call_role_value(
    state: &ProxyState,
    role: &ModelRef,
    body: Value,
    original_headers: &HeaderMap,
) -> Result<Value, ProxyError> {
    let provider = provider_for_role(state, role)?;

    let mut headers = original_headers.clone();
    for name in [
        header::AUTHORIZATION,
        header::HeaderName::from_static("x-api-key"),
        header::HeaderName::from_static("x-goog-api-key"),
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::HeaderName::from_static("accept-encoding"),
    ] {
        headers.remove(name);
    }

    let app_type = role.app_type.app_type();
    let endpoint = match role.app_type {
        ModelApp::Claude => "/v1/messages",
        ModelApp::Codex => "/v1/responses",
    };
    let mut ctx = RequestContext::new_with_provider(
        state,
        &body,
        &headers,
        app_type.clone(),
        "Orchestration",
        role.app_type.as_str(),
        provider,
    )
    .await?;
    let mut extensions = Extensions::new();
    let body_len = serde_json::to_vec(&body)
        .map_err(|error| ProxyError::Internal(error.to_string()))?
        .len();
    extensions.insert(ClientRequestBodyBytes(body_len));
    let forwarder = ctx.create_forwarder(state);
    let mut result = forwarder
        .forward_with_retry(
            &app_type,
            Method::POST,
            endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
        .map_err(|error| error.error)?;
    let connection_guard = result.connection_guard.take();
    ctx.provider = result.provider;
    ctx.outbound_model = result.outbound_model.take();
    let timeout = Duration::from_secs(1800);
    let (response_headers, status, bytes) =
        read_decoded_body(result.response, ctx.tag, timeout).await?;
    drop(connection_guard);
    if !status.is_success() {
        let body = String::from_utf8_lossy(&bytes);
        return Err(ProxyError::UpstreamError {
            status: status.as_u16(),
            body: Some(body.chars().take(2000).collect()),
        });
    }
    parse_role_value(role.app_type, &response_headers, &bytes)
}

fn role_request_body(role: &ModelRef, prompt: &str, max_output_tokens: u64) -> Value {
    match role.app_type {
        ModelApp::Claude => json!({
            "model": role.model,
            "max_tokens": max_output_tokens,
            "stream": false,
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": prompt}]
            }]
        }),
        ModelApp::Codex => json!({
            "model": role.model,
            "max_output_tokens": max_output_tokens,
            "stream": false,
            "input": [{
                "role": "user",
                "content": [{"type": "input_text", "text": prompt}]
            }]
        }),
    }
}

fn worker_request_body(
    profile: &Profile,
    original_body: &Value,
    prompt: &str,
    max_output_tokens: u64,
    outer_protocol: ModelApp,
) -> Result<Value, ProxyError> {
    let mut body = match profile.worker.app_type {
        ModelApp::Claude => original_body.clone(),
        ModelApp::Codex => {
            if outer_protocol != ModelApp::Codex {
                return Err(ProxyError::TransformError(
                    "Cross-protocol tool requests cannot be bridged safely".to_string(),
                ));
            }
            if original_body.get("messages").is_some() && original_body.get("input").is_none() {
                openai_compat::chat_completions_request_to_codex_responses(original_body.clone())?
            } else {
                original_body.clone()
            }
        }
    };
    let object = body.as_object_mut().ok_or_else(|| {
        ProxyError::InvalidRequest("Orchestration request body must be an object".to_string())
    })?;
    object.insert(
        "model".to_string(),
        Value::String(profile.worker.model.clone()),
    );
    object.insert("stream".to_string(), Value::Bool(false));
    match profile.worker.app_type {
        ModelApp::Claude => {
            object.insert(
                "system".to_string(),
                merge_claude_system(object.get("system"), prompt),
            );
            object.insert(
                "max_tokens".to_string(),
                Value::Number(max_output_tokens.into()),
            );
        }
        ModelApp::Codex => {
            let instructions = object
                .get("instructions")
                .and_then(Value::as_str)
                .unwrap_or("");
            object.insert(
                "instructions".to_string(),
                Value::String(if instructions.trim().is_empty() {
                    prompt.to_string()
                } else {
                    format!("{instructions}\n\n{prompt}")
                }),
            );
            object.insert(
                "max_output_tokens".to_string(),
                Value::Number(max_output_tokens.into()),
            );
        }
    }
    Ok(body)
}

fn merge_claude_system(existing: Option<&Value>, prompt: &str) -> Value {
    match existing {
        Some(Value::String(value)) if !value.trim().is_empty() => {
            Value::String(format!("{value}\n\n{prompt}"))
        }
        Some(Value::Array(blocks)) => {
            let mut merged = blocks.clone();
            merged.push(json!({"type": "text", "text": prompt}));
            Value::Array(merged)
        }
        _ => Value::String(prompt.to_string()),
    }
}

fn protocol_for_app(app: &AppType) -> Option<ModelApp> {
    match app {
        AppType::Claude | AppType::ClaudeDesktop => Some(ModelApp::Claude),
        AppType::Codex => Some(ModelApp::Codex),
        _ => None,
    }
}

fn parse_role_value(
    app_type: ModelApp,
    headers: &HeaderMap,
    bytes: &Bytes,
) -> Result<Value, ProxyError> {
    let body = String::from_utf8_lossy(bytes);
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"))
        || [":", "event:", "data:"]
            .iter()
            .any(|marker| body.trim_start().starts_with(*marker))
    {
        return parse_sse_response(app_type, &body);
    }
    let value = serde_json::from_slice::<Value>(bytes).map_err(|error| {
        if error.is_eof() {
            role_response_pending()
        } else {
            ProxyError::TransformError("Orchestration could not decode the role response".into())
        }
    })?;
    let event = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    check_role_terminal_failure(event, &value)?;
    if matches!(
        value
            .pointer("/response/status")
            .or_else(|| value.get("status"))
            .and_then(Value::as_str),
        Some("queued" | "in_progress")
    ) {
        return Err(role_response_pending());
    }
    Ok(value)
}

fn role_response_pending() -> ProxyError {
    ProxyError::ResponsePending("Orchestration received no conclusive role response".into())
}

fn cancelled_role_error(status: StatusCode, message: &'static str) -> ProxyError {
    ProxyError::UpstreamError {
        status: status.as_u16(),
        body: Some(
            json!({"error": {"code": "cancelled", "message": message, "retryable": false}})
                .to_string(),
        ),
    }
}

fn role_failure_error(event: &str, payload: &Value) -> ProxyError {
    if let Some(exclusion) = codex_terminal::terminal_continuation_exclusion(event, payload) {
        // Preserve the canonical exclusion independently of automatic retry
        // precedence. Mixed auth/capacity/usage fields must never reclassify a
        // confirmed cancellation or inconclusive response.
        return match exclusion {
            codex_terminal::TerminalContinuationExclusion::Cancelled => cancelled_role_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Upstream role was cancelled",
            ),
            codex_terminal::TerminalContinuationExclusion::Pending => role_response_pending(),
        };
    }
    let code = codex_terminal::terminal_error_code(event, payload);
    // Preserve only normalized evidence: the provider's message and response
    // body may contain sensitive role content and are never needed by fallback.
    let facts = usage_limit_facts(event, payload);
    let (status, code, message, retryable) = if let Some(period) = facts.period {
        let code = match period {
            UsageLimitPeriod::Daily => "daily_usage_limit_exceeded",
            UsageLimitPeriod::Weekly => "weekly_usage_limit_exceeded",
            UsageLimitPeriod::Monthly => "monthly_usage_limit_exceeded",
        };
        (429, code, "Upstream role reached its usage limit", false)
    } else if code.is_none() && facts.temporary {
        (
            429,
            "usage_limit_reached",
            "Upstream role reached its usage limit. Try again later.",
            true,
        )
    } else if facts.deferred_typed {
        (
            429,
            "usage_limit_reached",
            "Upstream role reached its usage limit",
            false,
        )
    } else if let Some(code) = code {
        let status = match code {
            "authentication_error" => 401,
            "permission_denied" => 403,
            _ => 422,
        };
        (status, code, "Upstream role did not complete", false)
    } else if facts.retry_decision == Some(true)
        || streaming_retry::is_capacity_error_payload(payload, None)
    {
        (
            503,
            "role_retryable_error",
            "Upstream role did not complete",
            true,
        )
    } else {
        (
            422,
            "role_terminal_error",
            "Upstream role did not complete",
            false,
        )
    };
    // Only include a positive retry flag. Synthesizing `false` for a known
    // usage-limit response would block manual recovery in the shared policy.
    let mut error = json!({"code": code, "message": message});
    if retryable {
        error["retryable"] = Value::Bool(true);
    }
    ProxyError::UpstreamError {
        status,
        body: Some(json!({"error": error}).to_string()),
    }
}

fn check_role_terminal_failure(event: &str, value: &Value) -> Result<(), ProxyError> {
    let status = value
        .pointer("/response/status")
        .or_else(|| value.get("status"))
        .and_then(Value::as_str);
    let event = match event {
        "response.failed"
        | "response.incomplete"
        | "response.cancelled"
        | "response.canceled"
        | "response.aborted"
        | "response.error"
        | "error" => event,
        _ => match status {
            Some("failed") => "response.failed",
            Some("incomplete") => "response.incomplete",
            Some("cancelled") => "response.cancelled",
            Some("canceled") => "response.canceled",
            Some("aborted") => "response.aborted",
            _ if value.get("error").is_some_and(|error| !error.is_null())
                || value
                    .pointer("/response/error")
                    .is_some_and(|error| !error.is_null()) =>
            {
                "error"
            }
            _ => return Ok(()),
        },
    };
    Err(role_failure_error(event, value))
}

fn parse_sse_response(app_type: ModelApp, body: &str) -> Result<Value, ProxyError> {
    let mut deltas = String::new();
    let mut codex_done = false;
    // Parse each complete frame once without normalizing/copying the full
    // buffered body. An unterminated tail cannot establish final success.
    for block in SseBlocks::new(body) {
        let mut event = None;
        let mut data = Vec::new();
        for line in block.lines() {
            if let Some(name) = strip_sse_field(line, "event") {
                event = Some(name.trim());
            } else if let Some(line) = strip_sse_field(line, "data") {
                data.push(line);
            }
        }
        let payload = match data.as_slice() {
            [] => continue,
            [line] => std::borrow::Cow::Borrowed(*line),
            _ => std::borrow::Cow::Owned(data.join("\n")),
        };
        if payload.trim() == "[DONE]" && event.is_none_or(|name| name == "message") {
            // Preserve the legacy Codex completion signal after text deltas.
            codex_done = app_type == ModelApp::Codex && !deltas.is_empty();
            continue;
        }
        let value = serde_json::from_str::<Value>(&payload).map_err(|_| role_response_pending())?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let event = event.filter(|event| *event != "message").unwrap_or(kind);
        check_role_terminal_failure(event, &value)?;
        if kind != event {
            check_role_terminal_failure(kind, &value)?;
        }
        match (app_type, event) {
            (ModelApp::Codex, "response.completed") => {
                let mut final_value = value
                    .get("response")
                    .filter(|value| value.is_object())
                    .cloned()
                    .ok_or_else(role_response_pending)?;
                if final_value
                    .get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status != "completed")
                {
                    return Err(role_response_pending());
                }
                if extract_response_text(app_type, &final_value).is_none() && !deltas.is_empty() {
                    final_value["output_text"] = json!(deltas);
                }
                return Ok(final_value);
            }
            (ModelApp::Codex, "response.output_text.delta") => {
                if let Some(text) = value.get("delta").and_then(Value::as_str) {
                    deltas.push_str(text);
                }
            }
            (ModelApp::Claude, "message_stop") => {
                return Ok(json!({"content": [{"type": "text", "text": deltas}]}));
            }
            (ModelApp::Claude, _) => {
                if let Some(text) = value
                    .pointer("/delta/text")
                    .and_then(Value::as_str)
                    .or_else(|| value.pointer("/content_block/text").and_then(Value::as_str))
                {
                    deltas.push_str(text);
                }
            }
            _ => {}
        }
    }
    if codex_done {
        Ok(json!({"output_text": deltas}))
    } else {
        Err(role_response_pending())
    }
}

fn extract_response_text(app_type: ModelApp, value: &Value) -> Option<String> {
    let mut text = String::new();
    match app_type {
        ModelApp::Claude => {
            if let Some(content) = value.get("content").and_then(Value::as_array) {
                for block in content {
                    if let Some(part) = block.get("text").and_then(Value::as_str) {
                        text.push_str(part);
                    }
                }
            }
        }
        ModelApp::Codex => {
            if let Some(output_text) = value.get("output_text").and_then(Value::as_str) {
                text.push_str(output_text);
            }
            if let Some(output) = value.get("output").and_then(Value::as_array) {
                for item in output {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for block in content {
                            if let Some(part) = block.get("text").and_then(Value::as_str) {
                                text.push_str(part);
                            }
                        }
                    }
                }
            }
            if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                for choice in choices {
                    if let Some(part) = choice.pointer("/message/content").and_then(Value::as_str) {
                        text.push_str(part);
                    } else if let Some(parts) =
                        choice.pointer("/message/content").and_then(Value::as_array)
                    {
                        for part in parts {
                            if let Some(value) = part.get("text").and_then(Value::as_str) {
                                text.push_str(value);
                            }
                        }
                    }
                }
            }
        }
    }
    (!text.is_empty()).then_some(text)
}

fn extract_task_text(body: &Value) -> String {
    let mut text = String::new();
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            if !matches!(role, "user" | "system") {
                continue;
            }
            append_content_text(&mut text, message.get("content"));
        }
    }
    if let Some(input) = body.get("input") {
        if let Some(input_text) = input.as_str() {
            text.push_str(input_text);
        } else if let Some(items) = input.as_array() {
            for item in items {
                if item.get("role").and_then(Value::as_str) == Some("user") {
                    append_content_text(&mut text, item.get("content"));
                }
            }
        }
    }
    let text = text.trim().to_string();
    if text.is_empty() && request_has_tools(body) {
        "Continue the current task using the tool results and conversation in this request."
            .to_string()
    } else {
        text
    }
}

fn append_content_text(output: &mut String, content: Option<&Value>) {
    let Some(content) = content else {
        return;
    };
    if let Some(value) = content.as_str() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(value);
    } else if let Some(blocks) = content.as_array() {
        for block in blocks {
            if let Some(value) = block
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| block.get("input_text").and_then(Value::as_str))
                .or_else(|| block.get("content").and_then(Value::as_str))
            {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(value);
            }
            if let Some(value) = block.get("output").and_then(Value::as_str) {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(value);
            }
        }
    }
}

fn verifier_accepts(verdict: &str) -> bool {
    let first = verdict.split_whitespace().next().unwrap_or("");
    matches!(
        first.to_ascii_lowercase().as_str(),
        "pass" | "passed" | "approved" | "approve" | "ok"
    )
}

fn request_has_tools(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
        || body.get("functions").is_some_and(|value| !value.is_null())
        || body.get("tool_choice").is_some()
}

fn has_tool_calls(app_type: ModelApp, value: &Value) -> bool {
    match app_type {
        ModelApp::Claude => value
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("tool_use" | "server_tool_use" | "computer_use")
                    )
                })
            }),
        ModelApp::Codex => {
            value
                .get("choices")
                .and_then(Value::as_array)
                .is_some_and(|choices| {
                    choices.iter().any(|choice| {
                        choice
                            .pointer("/message/tool_calls")
                            .and_then(Value::as_array)
                            .is_some_and(|calls| !calls.is_empty())
                            || choice.pointer("/message/function_call").is_some()
                    })
                })
                || value
                    .get("output")
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            matches!(
                                item.get("type").and_then(Value::as_str),
                                Some(
                                    "function_call"
                                        | "custom_tool_call"
                                        | "tool_search_call"
                                        | "computer_call"
                                )
                            )
                        })
                    })
        }
    }
}

fn normalize_worker_value(original_body: &Value, mut worker_value: Value) -> Value {
    if let Some(model) = original_body.get("model").cloned() {
        worker_value["model"] = model;
    }
    if let Some(id) = worker_value.get("id").cloned() {
        if worker_value.get("object").is_none()
            && id.as_str().is_some_and(|value| value.starts_with("msg_"))
        {
            worker_value["id"] = id;
        }
    }
    worker_value
}

fn build_client_response(
    outer_app: &AppType,
    endpoint: &str,
    is_stream: bool,
    model: &str,
    answer: &str,
) -> Result<Response, ProxyError> {
    let is_chat = endpoint.contains("chat/completions");
    let value = if matches!(outer_app, AppType::Claude | AppType::ClaudeDesktop) {
        json!({
            "id": format!("msg_{}", uuid::Uuid::new_v4()),
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": answer}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 0, "output_tokens": answer.chars().count()}
        })
    } else if is_chat {
        json!({
            "id": format!("chatcmpl-{}", uuid::Uuid::new_v4()),
            "object": "chat.completion",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": answer},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 0, "completion_tokens": answer.chars().count(), "total_tokens": answer.chars().count()}
        })
    } else {
        json!({
            "id": format!("resp_{}", uuid::Uuid::new_v4()),
            "object": "response",
            "created_at": chrono::Utc::now().timestamp(),
            "status": "completed",
            "model": model,
            "output_text": answer,
            "output": [{
                "id": format!("msg_{}", uuid::Uuid::new_v4()),
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": answer, "annotations": []}]
            }],
            "usage": {"input_tokens": 0, "output_tokens": answer.chars().count(), "total_tokens": answer.chars().count()}
        })
    };

    if !is_stream {
        return response_from_json(value);
    }
    let body = if matches!(outer_app, AppType::Claude | AppType::ClaudeDesktop) {
        anthropic_sse(&value, answer)?
    } else if is_chat {
        chat_sse(&value, answer)?
    } else {
        responses_sse(&value)?
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from(body))
        .map_err(|error| ProxyError::Internal(format!("Failed to build SSE response: {error}")))
}

fn build_client_tool_response(
    outer_app: &AppType,
    endpoint: &str,
    is_stream: bool,
    model: &str,
    mut value: Value,
) -> Result<Response, ProxyError> {
    value["model"] = Value::String(model.to_string());
    let value = if endpoint.contains("chat/completions") {
        openai_compat::codex_responses_to_chat_completion(value, model)?
    } else {
        value
    };
    if !is_stream {
        return response_from_json(value);
    }
    let body = if matches!(outer_app, AppType::Claude | AppType::ClaudeDesktop) {
        anthropic_tool_sse(&value)?
    } else if endpoint.contains("chat/completions") {
        chat_tool_sse(&value)?
    } else {
        responses_tool_sse(&value)?
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from(body))
        .map_err(|error| {
            ProxyError::Internal(format!("Failed to build tool SSE response: {error}"))
        })
}

fn response_from_json(value: Value) -> Result<Response, ProxyError> {
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| ProxyError::Internal(format!("Failed to serialize response: {error}")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .map_err(|error| ProxyError::Internal(format!("Failed to build response: {error}")))
}

fn anthropic_sse(value: &Value, answer: &str) -> Result<Bytes, ProxyError> {
    let message_start = serde_json::to_string(&json!({
        "type": "message_start",
        "message": value
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let block_start = serde_json::to_string(&json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "text", "text": ""}
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let delta = serde_json::to_string(&json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": answer}
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let body = format!(
        "event: message_start\ndata: {message_start}\n\n\
         event: content_block_start\ndata: {block_start}\n\n\
         event: content_block_delta\ndata: {delta}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":{}}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
        answer.chars().count()
    );
    Ok(Bytes::from(body))
}

fn anthropic_tool_sse(value: &Value) -> Result<Bytes, ProxyError> {
    let message_start = serde_json::to_string(&json!({
        "type": "message_start",
        "message": value
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let mut body = format!("event: message_start\ndata: {message_start}\n\n");
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (index, block) in blocks.iter().enumerate() {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("tool_use");
        let start = serde_json::to_string(&json!({
            "type": "content_block_start",
            "index": index,
            "content_block": block
        }))
        .map_err(|error| ProxyError::Internal(error.to_string()))?;
        body.push_str(&format!("event: content_block_start\ndata: {start}\n\n"));
        if block_type == "tool_use" {
            if let Some(input) = block.get("input") {
                let input_json = serde_json::to_string(input)
                    .map_err(|error| ProxyError::Internal(error.to_string()))?;
                let delta = serde_json::to_string(&json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": input_json}
                }))
                .map_err(|error| ProxyError::Internal(error.to_string()))?;
                body.push_str(&format!("event: content_block_delta\ndata: {delta}\n\n"));
            }
        }
        let stop = serde_json::to_string(&json!({
            "type": "content_block_stop",
            "index": index
        }))
        .map_err(|error| ProxyError::Internal(error.to_string()))?;
        body.push_str(&format!("event: content_block_stop\ndata: {stop}\n\n"));
    }
    body.push_str(
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":0}}\n\n",
    );
    body.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
    Ok(Bytes::from(body))
}

fn responses_sse(value: &Value) -> Result<Bytes, ProxyError> {
    let id = value
        .get("id")
        .cloned()
        .unwrap_or_else(|| json!("resp_ccswitch"));
    let model = value.get("model").cloned().unwrap_or_else(|| json!(""));
    let text = value
        .get("output_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = format!(
        "event: response.created\ndata: {}\n\n\
         event: response.in_progress\ndata: {}\n\n\
         event: response.output_text.delta\ndata: {}\n\n\
         event: response.completed\ndata: {}\n\n",
        serde_json::to_string(&json!({"type":"response.created","response":{"id":id,"object":"response","status":"in_progress","model":model,"output":[]}}))
            .map_err(|error| ProxyError::Internal(error.to_string()))?,
        serde_json::to_string(&json!({"type":"response.in_progress","response":{"id":id,"object":"response","status":"in_progress","model":model,"output":[]}}))
            .map_err(|error| ProxyError::Internal(error.to_string()))?,
        serde_json::to_string(&json!({"type":"response.output_text.delta","delta":text}))
            .map_err(|error| ProxyError::Internal(error.to_string()))?,
        serde_json::to_string(&json!({"type":"response.completed","response":value}))
            .map_err(|error| ProxyError::Internal(error.to_string()))?,
    );
    Ok(Bytes::from(body))
}

fn chat_sse(value: &Value, answer: &str) -> Result<Bytes, ProxyError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-ccswitch");
    let model = value.get("model").and_then(Value::as_str).unwrap_or("");
    let chunk = serde_json::to_string(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{"index":0,"delta":{"role":"assistant","content":answer},"finish_reason":null}]
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let done = serde_json::to_string(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{"index":0,"delta":{},"finish_reason":"stop"}]
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    Ok(Bytes::from(format!(
        "data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"
    )))
}

fn chat_tool_sse(value: &Value) -> Result<Bytes, ProxyError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-ccswitch");
    let model = value.get("model").and_then(Value::as_str).unwrap_or("");
    let tool_calls = value
        .pointer("/choices/0/message/tool_calls")
        .cloned()
        .or_else(|| {
            value
                .pointer("/choices/0/message/function_call")
                .map(|call| {
                    json!([{
                        "id": format!("call_{}", uuid::Uuid::new_v4()),
                        "type": "function",
                        "function": call
                    }])
                })
        })
        .unwrap_or_else(|| json!([]));
    let chunk = serde_json::to_string(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{"index":0,"delta":{"role":"assistant","tool_calls":tool_calls},"finish_reason":null}]
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let done = serde_json::to_string(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{"index":0,"delta":{},"finish_reason":"tool_calls"}]
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    Ok(Bytes::from(format!(
        "data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"
    )))
}

fn responses_tool_sse(value: &Value) -> Result<Bytes, ProxyError> {
    let id = value
        .get("id")
        .cloned()
        .unwrap_or_else(|| json!("resp_ccswitch"));
    let model = value.get("model").cloned().unwrap_or_else(|| json!(""));
    let output = value.get("output").cloned().unwrap_or_else(|| json!([]));
    let created = serde_json::to_string(&json!({
        "type": "response.created",
        "response": {"id": id, "object": "response", "status": "in_progress", "model": model, "output": []}
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    let mut body = format!("event: response.created\ndata: {created}\n\n");
    if let Some(items) = output.as_array() {
        for (index, item) in items.iter().enumerate() {
            let added = serde_json::to_string(&json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": item
            }))
            .map_err(|error| ProxyError::Internal(error.to_string()))?;
            body.push_str(&format!(
                "event: response.output_item.added\ndata: {added}\n\n"
            ));
            let done = serde_json::to_string(&json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item
            }))
            .map_err(|error| ProxyError::Internal(error.to_string()))?;
            body.push_str(&format!(
                "event: response.output_item.done\ndata: {done}\n\n"
            ));
        }
    }
    let completed = serde_json::to_string(&json!({
        "type": "response.completed",
        "response": value
    }))
    .map_err(|error| ProxyError::Internal(error.to_string()))?;
    body.push_str(&format!("event: response.completed\ndata: {completed}\n\n"));
    Ok(Bytes::from(body))
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_queue_timeout_cannot_fall_back_to_another_dispatch() {
        let failure =
            super::ProfileFailure::from(crate::proxy::error::ProxyError::AdmissionQueueTimeout {
                provider_id: "fixture".into(),
                max_in_flight: 2,
                waited_ms: 30000,
            });
        assert!(!failure.allow_direct);
    }

    use super::*;

    #[test]
    fn extracts_text_from_supported_request_shapes() {
        let claude = json!({
            "messages": [
                {"role": "system", "content": "Be precise."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Implement the feature."}
                ]}
            ]
        });
        assert_eq!(
            extract_task_text(&claude),
            "Be precise.\nImplement the feature."
        );

        let responses = json!({
            "input": [
                {"role": "user", "content": [
                    {"type": "input_text", "text": "Verify the result."}
                ]}
            ]
        });
        assert_eq!(extract_task_text(&responses), "Verify the result.");
    }

    #[test]
    fn parses_sse_without_double_counting_deltas() {
        let claude = "event: content_block_delta\r\ndata: {\"delta\":{\"text\":\"one\"}}\r\n\r\n\
                      event: content_block_delta\r\ndata: {\"delta\":{\"text\":\" two\"}}\r\n\r\n\
                      event: message_stop\r\ndata: {\"type\":\"message_stop\"}\r\n\r\n";
        let value = parse_sse_response(ModelApp::Claude, claude).unwrap();
        assert_eq!(
            extract_response_text(ModelApp::Claude, &value).as_deref(),
            Some("one two")
        );

        let codex = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"one\"}\n\n\
                     data: {\"type\":\"response.output_text.delta\",\"delta\":\" two\"}\n\n\
                     data: [DONE]\n\n";
        let value = parse_sse_response(ModelApp::Codex, codex).unwrap();
        assert_eq!(
            extract_response_text(ModelApp::Codex, &value).as_deref(),
            Some("one two")
        );
    }

    #[test]
    fn profile_role_stream_never_treats_partial_output_as_success() {
        for (protocol, delta, error, status) in [
            (
                ModelApp::Codex,
                r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                r#"event: response.incomplete
data: {"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
                422,
            ),
            (
                ModelApp::Codex,
                r#"data: {"type":"response.output_text.delta","delta":"partial"}"#,
                r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"authentication_error","message":"sensitive placeholder"}}}"#,
                401,
            ),
            (
                ModelApp::Claude,
                r#"data: {"type":"content_block_delta","delta":{"text":"partial"}}"#,
                r#"event: error
data: {"error":{"type":"permission_denied","message":"sensitive placeholder"}}"#,
                403,
            ),
        ] {
            let interrupted = format!("{delta}\n\n");
            assert!(matches!(
                parse_sse_response(protocol, &interrupted),
                Err(ProxyError::ResponsePending(_))
            ));
            let failed = format!("{interrupted}{error}\n\ndata: [DONE]\n\n");
            let error = parse_sse_response(protocol, &failed).unwrap_err();
            assert!(
                matches!(error, ProxyError::UpstreamError { status: actual, .. } if actual == status)
            );
            assert!(!error.to_string().contains("sensitive placeholder"));
        }
    }

    #[test]
    fn profile_role_stream_explicit_cancellation_overrides_retryable_usage_error() {
        let body = concat!(
            "event: response.cancelled\n",
            "data: {\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"Usage limit reached. Try again later.\",\"retryable\":true}}\n\n",
        );
        let error = parse_sse_response(ModelApp::Codex, body).unwrap_err();
        let ProxyError::UpstreamError {
            body: Some(body), ..
        } = &error
        else {
            panic!("expected a confirmed terminal failure");
        };
        let payload = codex_terminal::terminal_error_payload(body);
        assert_eq!(
            codex_terminal::terminal_error_code("error", &payload),
            Some("invalid_request_error")
        );
        assert_eq!(payload["error"]["code"], "cancelled");
        assert!(codex_terminal::terminal_excludes_manual_continuation(
            "error", &payload
        ));
        assert!(!codex_terminal::is_deferred_usage_limit("error", &payload));
        assert!(!ProfileFailure::from(error).allow_direct);
    }

    #[test]
    fn profile_role_preserves_canonical_pending_before_named_cancellation() {
        let body = concat!(
            "event: response.cancelled\n",
            "data: {\"error\":{\"code\":\"response_pending\",\"message\":\"authentication error\",\"retryable\":true}}\n\n",
        );
        let error = parse_sse_response(ModelApp::Codex, body).unwrap_err();
        assert!(matches!(error, ProxyError::ResponsePending(_)));
    }

    #[test]
    fn profile_role_preserves_named_cancellation_over_mixed_auth_failure() {
        let body = concat!(
            "event: response.cancelled\n",
            "data: {\"error\":{\"code\":\"authentication_error\",\"message\":\"cancelled by upstream\",\"retryable\":true}}\n\n",
        );
        let error = parse_sse_response(ModelApp::Codex, body).unwrap_err();
        let ProxyError::UpstreamError {
            body: Some(body), ..
        } = error
        else {
            panic!("expected a confirmed cancellation");
        };
        let payload = codex_terminal::terminal_error_payload(&body);
        assert_eq!(payload["error"]["code"], "cancelled");
        assert_eq!(payload["error"]["retryable"], false);
    }
    #[test]
    fn profile_role_does_not_normalize_mixed_pending_or_stop_as_auth_failure() {
        use axum::response::IntoResponse;

        #[derive(Clone, Copy)]
        enum TerminalExclusionExpectation {
            Pending,
            Cancelled,
        }

        for (code, expected) in [
            (
                "cc_switch_response_result_unknown",
                TerminalExclusionExpectation::Pending,
            ),
            ("AbortError", TerminalExclusionExpectation::Cancelled),
        ] {
            let payload = json!({
                "status": "failed",
                "error": {"code": code, "message": "authentication error", "retryable": true},
                "output_text": "partial"
            });
            assert_eq!(
                codex_terminal::terminal_error_code("response.failed", &payload),
                Some("authentication_error")
            );
            let error = parse_role_value(
                ModelApp::Codex,
                &HeaderMap::new(),
                &Bytes::from(payload.to_string()),
            )
            .unwrap_err();
            match (&expected, &error) {
                (TerminalExclusionExpectation::Pending, ProxyError::ResponsePending(_)) => {}
                (
                    TerminalExclusionExpectation::Cancelled,
                    ProxyError::UpstreamError {
                        status,
                        body: Some(body),
                    },
                ) => {
                    assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY.as_u16());
                    let projected = codex_terminal::terminal_error_payload(body);
                    assert_eq!(projected["error"]["code"], "cancelled");
                    assert_eq!(projected["error"]["retryable"], false);
                }
                _ => panic!("unexpected exclusion result for {code}: {error:?}"),
            }
            let failure = ProfileFailure::from(error);
            assert!(!failure.allow_direct);
            let response = failure.error.into_response();
            assert!(
                (matches!(expected, TerminalExclusionExpectation::Pending)
                    && response.status() == StatusCode::FAILED_DEPENDENCY)
                    || (matches!(expected, TerminalExclusionExpectation::Cancelled)
                        && response.status() == StatusCode::UNPROCESSABLE_ENTITY)
            );
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
        }
    }

    #[test]
    fn profile_role_json_checks_failure_before_accepting_tools_or_text() {
        let headers = HeaderMap::new();
        for (raw, expected) in [
            (
                r#"{"status":"failed","error":{"code":"daily_usage_limit_exceeded","message":"Daily usage limit exceeded."},"output":[{"type":"function_call","call_id":"fixture","arguments":"{}"}]}"#,
                429,
            ),
            (r#"{"status":"incomplete","output_text":"partial"}"#, 422),
            (
                r#"{"type":"error","error":{"type":"permission_denied"},"output_text":"partial"}"#,
                403,
            ),
        ] {
            let error = parse_role_value(
                ModelApp::Codex,
                &headers,
                &Bytes::from_static(raw.as_bytes()),
            )
            .unwrap_err();
            assert!(
                matches!(error, ProxyError::UpstreamError { status, .. } if status == expected)
            );
            if expected == 429 {
                let ProxyError::UpstreamError {
                    body: Some(body), ..
                } = error
                else {
                    unreachable!()
                };
                assert!(codex_terminal::is_deferred_usage_limit(
                    "error",
                    &codex_terminal::terminal_error_payload(&body)
                ));
            }
        }
        let completed = Bytes::from_static(br#"{"status":"completed","output_text":"final"}"#);
        let value = parse_role_value(ModelApp::Codex, &headers, &completed).unwrap();
        assert_eq!(value["output_text"], "final");
        let pending = Bytes::from_static(br#"{"status":"in_progress","output_text":"partial"}"#);
        assert!(matches!(
            parse_role_value(ModelApp::Codex, &headers, &pending),
            Err(ProxyError::ResponsePending(_))
        ));
    }

    #[test]
    fn profile_role_period_failures_keep_the_canonical_period_code() {
        let headers = HeaderMap::new();
        for (message, expected) in [
            ("Daily usage limit exceeded.", "daily_usage_limit_exceeded"),
            ("Weekly usage limit reached.", "weekly_usage_limit_exceeded"),
            (
                "Monthly usage limit reached.",
                "monthly_usage_limit_exceeded",
            ),
        ] {
            let raw = format!(r#"{{"status":"failed","error":{{"message":"{message}"}}}}"#);
            let error = parse_role_value(
                ModelApp::Codex,
                &headers,
                &Bytes::from(raw.as_bytes().to_vec()),
            )
            .unwrap_err();
            let ProxyError::UpstreamError {
                status,
                body: Some(body),
            } = error
            else {
                panic!("period failure must be an upstream error: {error:?}");
            };
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert!(
                body.contains(&format!("\"code\":\"{expected}\"")),
                "lost the period code in {body}"
            );
        }
    }

    #[tokio::test]
    async fn profile_preserves_typed_failures_and_only_runs_safe_direct_fallback() {
        use std::cell::Cell;

        let calls = Cell::new(0);
        let direct = || {
            calls.set(calls.get() + 1);
            std::future::ready(Err::<(), _>(ProxyError::Timeout("fixture fallback".into())))
        };
        let failure = || ProxyError::UpstreamError {
            status: 503,
            body: Some(r#"{"error":{"retryable":true,"code":"role_retryable_error"}}"#.into()),
        };
        assert!(matches!(
            finish_profile_failure(failure().into(), "fail_closed", direct).await,
            Err(ProxyError::UpstreamError { status: 503, .. })
        ));
        for error in [
            ProxyError::ResponsePending("fixture pending".into()),
            ProxyError::UpstreamError {
                status: 503,
                body: Some(r#"{"error":{"retryable":true,"code":"authentication_error"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: Some(r#"{"error":{"retryable":true,"code":"AbortError"}}"#.into()),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: Some(
                    r#"{"error":{"retryable":true,"code":"cc_switch_response_result_unknown"}}"#
                        .into(),
                ),
            },
            ProxyError::UpstreamError {
                status: 503,
                body: None,
            },
        ] {
            let expected = error.to_string();
            assert_eq!(
                finish_profile_failure(error.into(), "direct", direct)
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        assert_eq!(calls.get(), 0);
        assert!(matches!(
            finish_profile_failure(failure().into(), "direct", direct).await,
            Err(ProxyError::Timeout(_))
        ));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn accepts_only_pass_like_verdicts() {
        assert!(verifier_accepts("PASS - all checks green"));
        assert!(verifier_accepts("approved"));
        assert!(!verifier_accepts("FAIL: missing tests"));
        assert!(!verifier_accepts("The result is probably okay"));
    }

    fn running_trace() -> Run {
        Run {
            id: format!("test-{}", uuid::Uuid::new_v4()),
            profile_id: "test".into(),
            app_type: "codex".into(),
            session_id: "session".into(),
            status: "running".into(),
            started_at: 1,
            finished_at: None,
            events: vec![Event {
                stage: "direct_fallback_started".into(),
                at: 2,
                role: Some("worker".into()),
                input_tokens: None,
                output_tokens: None,
            }],
        }
    }

    fn assert_terminal_cancellation(error: ProxyError) {
        let ProxyError::UpstreamError {
            status: 400,
            body: Some(body),
        } = &error
        else {
            panic!("local cancellation must keep its 400 status and a structured stop marker");
        };
        let payload = codex_terminal::terminal_error_payload(body);
        assert_eq!(payload["error"]["code"], "cancelled");
        assert!(codex_terminal::terminal_excludes_manual_continuation(
            "error", &payload
        ));
        assert!(!ProfileFailure::from(error).allow_direct);
    }

    #[tokio::test]
    async fn cancellation_wakes_pending_profile_work_and_keeps_the_trace() {
        let db = Database::memory().unwrap();
        let mut run = running_trace();
        let unrelated = running_trace();
        let cancellation = ActiveRunCancellation::register(&run.id);
        persist_run(&db, &run).unwrap();
        persist_run(&db, &unrelated).unwrap();
        let (started, awaiting) = tokio::sync::oneshot::channel();
        let work = cancellation.wait_for(async {
            started.send(()).unwrap();
            std::future::pending::<Result<(), ProxyError>>().await
        });
        let stop = async {
            awaiting.await.unwrap();
            assert!(!request_cancel(&db, &unrelated.id).unwrap());
            assert!(request_cancel(&db, &run.id).unwrap());
            assert!(!request_cancel(&db, &run.id).unwrap());
        };
        let (response, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, stop) })
                .await
                .expect("cancellation should wake work even when the role never responds");
        assert_terminal_cancellation(finish_profile_run(&db, &mut run, response).unwrap_err());

        let trace = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(trace.status, "cancelled");
        assert!(trace.finished_at.is_some());
        assert_eq!(trace.events.len(), 1);
        assert_eq!(trace.events[0].stage, "direct_fallback_started");
        drop(cancellation);
        assert!(!active_run_wakeups().contains_key(&run.id));
    }

    #[test]
    fn cancellation_accepted_after_role_completion_overrides_the_reply() {
        let db = Database::memory().unwrap();
        let mut run = running_trace();
        let _cancellation = ActiveRunCancellation::register(&run.id);
        persist_run(&db, &run).unwrap();

        run.status = "fallback".into();
        assert!(request_cancel(&db, &run.id).unwrap());
        assert_terminal_cancellation(finish_profile_run(&db, &mut run, Ok(())).unwrap_err());
        assert!(!request_cancel(&db, &run.id).unwrap());
        let trace = db.get_orchestration_run(&run.id).unwrap().unwrap();
        assert_eq!(trace.status, "cancelled");
        assert_eq!(trace.finished_at, run.finished_at);
        assert_eq!(trace.events[0].stage, "direct_fallback_started");
    }

    #[test]
    fn detects_tool_requests_and_protocol_native_tool_calls() {
        let request = json!({
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "tool_choice": "auto"
        });
        assert!(request_has_tools(&request));
        assert!(!request_has_tools(
            &json!({"messages": [{"role": "user", "content": "hi"}]})
        ));

        let claude = json!({
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}]
        });
        assert!(has_tool_calls(ModelApp::Claude, &claude));

        let codex = json!({
            "output": [{"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{}"}]
        });
        assert!(has_tool_calls(ModelApp::Codex, &codex));
    }

    #[test]
    fn worker_tool_body_uses_the_matching_protocol_shape() {
        let mut profile = crate::orchestration::fixture().profiles[0].clone();
        let chat_request = json!({
            "model": "ccsm-orch/test",
            "messages": [{"role": "user", "content": "Inspect the repository."}],
            "tools": [{"type": "function", "function": {"name": "read_file"}}]
        });
        let codex_body = worker_request_body(
            &profile,
            &chat_request,
            "Follow the plan.",
            4096,
            ModelApp::Codex,
        )
        .unwrap();
        assert!(codex_body.get("input").is_some());
        assert!(codex_body.get("messages").is_none());
        assert_eq!(codex_body["stream"], json!(false));

        let error = worker_request_body(
            &profile,
            &chat_request,
            "Follow the plan.",
            4096,
            ModelApp::Claude,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Cross-protocol tool requests cannot be bridged safely"));

        profile.worker.app_type = ModelApp::Claude;
        let claude_body = worker_request_body(
            &profile,
            &chat_request,
            "Follow the plan.",
            4096,
            ModelApp::Claude,
        )
        .unwrap();
        assert!(claude_body.get("messages").is_some());
        assert!(claude_body["system"]
            .as_str()
            .is_some_and(|value| value.contains("Follow the plan.")));
    }

    #[test]
    fn claude_desktop_uses_claude_protocol_for_orchestration() {
        assert_eq!(
            protocol_for_app(&AppType::ClaudeDesktop),
            Some(ModelApp::Claude)
        );
        assert!(resolve_route(
            &crate::orchestration::fixture(),
            "claude-desktop",
            "ccsm-orch/test"
        )
        .is_ok());
    }

    #[test]
    fn tool_continuation_without_new_user_text_still_has_a_planner_task() {
        let body = json!({
            "tools": [{"type": "function", "function": {"name": "read_file"}}],
            "messages": [{
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]
            }]
        });
        assert_eq!(extract_task_text(&body), "ok");
    }

    #[test]
    fn chat_tool_response_projects_from_codex_responses_shape() {
        let response = build_client_tool_response(
            &AppType::Codex,
            "/chat/completions",
            false,
            "ccsm-orch/test",
            json!({
                "id": "resp_1",
                "model": "worker",
                "output": [{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": "{\"path\":\"README.md\"}"
                }]
            }),
        )
        .unwrap();
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
    }
}
