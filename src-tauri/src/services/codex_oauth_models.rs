//! Codex OAuth model list service.
//!
//! ChatGPT Codex exposes models through `chatgpt.com/backend-api/codex/models`,
//! which is not an OpenAI-compatible `/v1/models` endpoint.

use crate::proxy::providers::CODEX_OAUTH_ORIGINATOR;
use crate::services::model_fetch::{
    explicit_positive_model_limit, extract_model_identity_fields, extract_output_modalities,
    read_bounded_model_body, read_model_fetch_error_body, FetchedModel, ModelBodyError,
    MAX_MODEL_RESPONSE_BYTES, MAX_MODEL_RESPONSE_ROWS,
};
use crate::services::proxy::OfficialCatalogPublication;
use once_cell::sync::Lazy;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Manager;
use tokio::sync::watch;

const CODEX_OAUTH_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const CODEX_PUBLIC_MODELS_URL: &str =
    "https://raw.githubusercontent.com/openai/codex/main/codex-rs/models-manager/models.json";
const CODEX_OAUTH_FETCH_TIMEOUT_SECS: u64 = 15;
const CODEX_PUBLIC_MODELS_FETCH_TIMEOUT_SECS: u64 = 10;
const CODEX_PUBLIC_MODELS_MAX_BYTES: usize = 8 * 1024 * 1024;
// A failed public GitHub fetch must not turn every synchronous config projection
// into another 10-second network wait. It is deliberately short: this is only
// an in-process outage backoff, not a replacement for the six-hour cache TTL.
const CODEX_PUBLIC_MODELS_FAILURE_COOLDOWN_SECS: u64 = 60;
const CODEX_OAUTH_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

static CODEX_PUBLIC_CATALOG_REFRESH_GATE: Lazy<Mutex<CatalogRefreshGate>> =
    Lazy::new(|| Mutex::new(CatalogRefreshGate::default()));
static CODEX_PUBLIC_CATALOG_APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> =
    std::sync::OnceLock::new();

const AUTHENTICATED_MODEL_LIMITS_TTL: Duration = Duration::from_secs(15 * 60);
const AUTHENTICATED_MODEL_LIMITS_MAX_ACCOUNTS: usize = 32;
const AUTHENTICATED_MODEL_LIMITS_MAX_MODELS: usize = 2_048;
const AUTHENTICATED_MODEL_LIMITS_MAX_ID_BYTES: usize = 256;

/// Only successful authenticated responses populate this process-local cache.
/// Store limits and model IDs, never tokens, account details, or instructions.
#[derive(Default)]
struct AuthenticatedModelLimitsCache {
    accounts: HashMap<String, (Instant, Vec<FetchedModel>)>,
    revision: u64,
}

impl AuthenticatedModelLimitsCache {
    fn prune_expired(&mut self, now: Instant) {
        let previous = self.accounts.len();
        self.accounts.retain(|_, (fetched_at, _)| {
            now.saturating_duration_since(*fetched_at) < AUTHENTICATED_MODEL_LIMITS_TTL
        });
        if self.accounts.len() != previous {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn record(&mut self, account_id: &str, models: &[FetchedModel], now: Instant) {
        let account_id = account_id.trim();
        if account_id.is_empty() || account_id.len() > AUTHENTICATED_MODEL_LIMITS_MAX_ID_BYTES {
            return;
        }
        self.prune_expired(now);
        if !self.accounts.contains_key(account_id)
            && self.accounts.len() >= AUTHENTICATED_MODEL_LIMITS_MAX_ACCOUNTS
        {
            if let Some(oldest) = self
                .accounts
                .iter()
                .min_by_key(|(_, (time, _))| *time)
                .map(|(id, _)| id.clone())
            {
                self.accounts.remove(&oldest);
            }
        }
        let limits = models
            .iter()
            .filter(|model| {
                !model.id.trim().is_empty()
                    && model.id.trim().len() <= AUTHENTICATED_MODEL_LIMITS_MAX_ID_BYTES
            })
            .take(AUTHENTICATED_MODEL_LIMITS_MAX_MODELS)
            .map(|model| FetchedModel {
                id: model.id.trim().to_string(),
                context_window: model.context_window.filter(|limit| *limit > 0),
                max_context_window: model.max_context_window.filter(|limit| *limit > 0),
                max_input_tokens: model.max_input_tokens.filter(|limit| *limit > 0),
                max_output_tokens: model.max_output_tokens.filter(|limit| *limit > 0),
                ..Default::default()
            })
            .collect();
        self.accounts.insert(account_id.to_string(), (now, limits));
        self.revision = self.revision.wrapping_add(1);
    }

    fn get(&mut self, account_id: &str, now: Instant) -> Vec<FetchedModel> {
        self.prune_expired(now);
        self.accounts
            .get(account_id.trim())
            .map(|(_, models)| models.clone())
            .unwrap_or_default()
    }
}

static AUTHENTICATED_MODEL_LIMITS: Lazy<Mutex<AuthenticatedModelLimitsCache>> =
    Lazy::new(|| Mutex::new(AuthenticatedModelLimitsCache::default()));

pub(crate) fn record_authenticated_model_limits(account_id: &str, models: &[FetchedModel]) {
    if let Ok(mut cache) = AUTHENTICATED_MODEL_LIMITS.lock() {
        cache.record(account_id, models, Instant::now());
    }
}

pub(crate) fn authenticated_model_limits(account_id: &str) -> Vec<FetchedModel> {
    AUTHENTICATED_MODEL_LIMITS
        .lock()
        .map(|mut cache| cache.get(account_id, Instant::now()))
        .unwrap_or_default()
}

pub(crate) fn authenticated_model_limits_revision() -> Option<u64> {
    let mut cache = AUTHENTICATED_MODEL_LIMITS.lock().ok()?;
    cache.prune_expired(Instant::now());
    Some(cache.revision)
}

pub(crate) fn register_public_catalog_app_handle(app_handle: tauri::AppHandle) {
    let _ = CODEX_PUBLIC_CATALOG_APP_HANDLE.set(app_handle);
}

fn schedule_catalog_reprojection(
    publication: Arc<OfficialCatalogPublication>,
    manual_projection: Option<watch::Receiver<bool>>,
) {
    let Some(app_handle) = CODEX_PUBLIC_CATALOG_APP_HANDLE.get() else {
        return;
    };
    let app_handle = app_handle.clone();
    tauri::async_runtime::spawn(reproject_catalog_if_unconfirmed(
        manual_projection,
        async move {
            let Some(state) = app_handle.try_state::<crate::store::AppState>() else {
                return;
            };
            if let Err(reason) =
                crate::commands::reproject_current_official_catalog_if_owned(&state, &publication)
                    .await
            {
                log::info!("skip automatic Codex catalog reprojection: {reason}");
            }
        },
    ));
}

async fn reproject_catalog_if_unconfirmed(
    manual_projection: Option<watch::Receiver<bool>>,
    reproject: impl std::future::Future<Output = ()>,
) {
    // Only attempt background reconciliation if no manual command confirms
    // the shared snapshot. Dropping the last sender ends the wait on decline,
    // failure, or cancellation, including a command that started the fetch.
    let confirmed = match manual_projection {
        Some(mut completion) => {
            let result = completion.wait_for(|applied| *applied).await;
            result.is_ok()
        }
        None => false,
    };
    if !confirmed {
        reproject.await;
    }
}

#[derive(Debug, Clone)]
enum CatalogRefreshOutcome {
    Refreshed(CommittedCatalogRefresh),
    CacheAlreadyFresh,
    Failed(Option<CatalogRefreshFailure>),
}

#[derive(Debug, Clone)]
struct CommittedCatalogRefresh {
    publication: Arc<OfficialCatalogPublication>,
    fetched_at: String,
    model_count: usize,
}

impl From<CommittedCatalogRefresh> for OfficialCatalogRefreshResult {
    fn from(refresh: CommittedCatalogRefresh) -> Self {
        Self {
            source: "openai_codex_models_json".to_string(),
            fetched_at: Some(refresh.fetched_at),
            model_count: refresh.model_count,
            used_stale_cache: false,
            refresh_error: None,
            publication: Some(refresh.publication),
        }
    }
}

#[derive(Debug, Clone)]
struct CatalogRefreshFailure {
    error: String,
    retained_snapshot: Option<(Option<String>, usize)>,
}

impl CatalogRefreshFailure {
    fn capture(error: String, report_retained_snapshot: bool) -> Self {
        Self {
            error,
            retained_snapshot: report_retained_snapshot
                .then(crate::codex_config::codex_public_official_models_cache_snapshot)
                .flatten(),
        }
    }
}

impl From<CatalogRefreshFailure> for OfficialCatalogRefreshResult {
    fn from(failure: CatalogRefreshFailure) -> Self {
        let used_stale_cache = failure.retained_snapshot.is_some();
        let (fetched_at, model_count) = failure.retained_snapshot.unwrap_or((None, 0));
        Self {
            source: if used_stale_cache {
                "stale_cache".to_string()
            } else {
                "unavailable".to_string()
            },
            fetched_at,
            model_count,
            used_stale_cache,
            refresh_error: Some(sanitize_public_catalog_error(&failure.error)),
            publication: None,
        }
    }
}

#[derive(Default)]
struct CatalogRefreshGate {
    in_flight: Option<CatalogRefreshAttempt>,
    retry_after: Option<Instant>,
}

struct CatalogRefreshAttempt {
    completion: watch::Sender<Option<CatalogRefreshOutcome>>,
    manual_projection: Option<watch::Sender<bool>>,
}

impl CatalogRefreshAttempt {
    fn new() -> Self {
        Self {
            completion: watch::channel(None).0,
            manual_projection: None,
        }
    }
}

struct JoinedCatalogRefresh {
    completion: watch::Receiver<Option<CatalogRefreshOutcome>>,
    manual_projection: watch::Sender<bool>,
}

impl CatalogRefreshGate {
    fn try_start(&mut self, now: Instant) -> bool {
        if self.in_flight.is_some()
            || self
                .retry_after
                .is_some_and(|retry_after| now < retry_after)
        {
            return false;
        }
        self.in_flight = Some(CatalogRefreshAttempt::new());
        true
    }

    fn start_or_join_forced(&mut self) -> Result<watch::Sender<bool>, JoinedCatalogRefresh> {
        let already_started = self.in_flight.is_some();
        let attempt = self
            .in_flight
            .get_or_insert_with(CatalogRefreshAttempt::new);
        let manual_projection = attempt
            .manual_projection
            .get_or_insert_with(|| watch::channel(false).0)
            .clone();
        if already_started {
            Err(JoinedCatalogRefresh {
                completion: attempt.completion.subscribe(),
                manual_projection,
            })
        } else {
            Ok(manual_projection)
        }
    }

    fn finish(
        &mut self,
        now: Instant,
        outcome: CatalogRefreshOutcome,
    ) -> Option<watch::Receiver<bool>> {
        self.retry_after = matches!(outcome, CatalogRefreshOutcome::Failed(_))
            .then_some(now + Duration::from_secs(CODEX_PUBLIC_MODELS_FAILURE_COOLDOWN_SECS));
        let attempt = self.in_flight.take()?;
        let manual_projection = attempt.manual_projection.map(|sender| sender.subscribe());
        attempt.completion.send_replace(Some(outcome));
        manual_projection
    }
}

async fn joined_catalog_request_result(
    mut join: JoinedCatalogRefresh,
) -> Option<(OfficialCatalogRefreshResult, watch::Sender<bool>)> {
    let outcome = join.completion.wait_for(Option::is_some).await.ok()?;
    let result = match outcome.as_ref()? {
        CatalogRefreshOutcome::Refreshed(refresh) => refresh.clone().into(),
        CatalogRefreshOutcome::Failed(Some(failure)) => failure.clone().into(),
        CatalogRefreshOutcome::CacheAlreadyFresh | CatalogRefreshOutcome::Failed(None) => {
            return None;
        }
    };
    Some((result, join.manual_projection))
}

#[cfg(test)]
async fn joined_catalog_request_refreshed(
    mut join: JoinedCatalogRefresh,
) -> Option<(CommittedCatalogRefresh, watch::Sender<bool>)> {
    let outcome = join.completion.wait_for(Option::is_some).await.ok()?;
    match outcome.as_ref()? {
        CatalogRefreshOutcome::Refreshed(refresh) => {
            Some((refresh.clone(), join.manual_projection))
        }
        CatalogRefreshOutcome::CacheAlreadyFresh | CatalogRefreshOutcome::Failed(_) => None,
    }
}

struct CatalogRefreshPermit<'a> {
    gate: &'a Mutex<CatalogRefreshGate>,
    finished: bool,
}

impl<'a> CatalogRefreshPermit<'a> {
    fn try_acquire(gate: &'a Mutex<CatalogRefreshGate>, now: Instant) -> Option<Self> {
        if !gate.lock().ok()?.try_start(now) {
            return None;
        }
        Some(Self {
            gate,
            finished: false,
        })
    }

    fn finish(mut self, outcome: CatalogRefreshOutcome) -> Option<watch::Receiver<bool>> {
        let manual_projection = self.complete(outcome);
        self.finished = true;
        manual_projection
    }

    fn fail(mut self, error: String) -> CatalogRefreshFailure {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let has_manual_request = gate
            .in_flight
            .as_ref()
            .is_some_and(|attempt| attempt.manual_projection.is_some());
        // Capture one consistent retained snapshot before another attempt can commit.
        let failure = CatalogRefreshFailure::capture(error, has_manual_request);
        gate.finish(
            Instant::now(),
            CatalogRefreshOutcome::Failed(has_manual_request.then(|| failure.clone())),
        );
        self.finished = true;
        failure
    }

    fn complete(&self, outcome: CatalogRefreshOutcome) -> Option<watch::Receiver<bool>> {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gate.finish(Instant::now(), outcome)
    }
}

impl Drop for CatalogRefreshPermit<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // Cancellation or unwinding between acquisition and completion
            // must never leave refreshes permanently disabled. Treat it as a
            // failed attempt so the normal short cooldown still applies.
            self.complete(CatalogRefreshOutcome::Failed(None));
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficialCatalogRefreshResult {
    pub source: String,
    pub fetched_at: Option<String>,
    pub model_count: usize,
    pub used_stale_cache: bool,
    pub refresh_error: Option<String>,
    #[serde(skip)]
    pub(crate) publication: Option<Arc<OfficialCatalogPublication>>,
}

/// 使用 ChatGPT OAuth access token 在线读取官方 Codex 模型列表。
///
/// 这里的失败分两层：HTTP 状态码失败说明请求已经到达 ChatGPT 后端；`send`
/// 失败则是 DNS、TLS、代理、超时或本机网络层问题，调用方可以再尝试本地缓存兜底。
pub async fn fetch_models_with_token(
    token: &str,
    workspace_id: &str,
) -> Result<Vec<FetchedModel>, String> {
    let client = crate::proxy::http_client::get();
    let response = client
        .get(CODEX_OAUTH_MODELS_URL)
        .query(&[("client_version", CODEX_OAUTH_CLIENT_VERSION)])
        .header("Authorization", format!("Bearer {token}"))
        .header("originator", CODEX_OAUTH_ORIGINATOR)
        .header("chatgpt-account-id", workspace_id)
        .timeout(Duration::from_secs(CODEX_OAUTH_FETCH_TIMEOUT_SECS))
        .send()
        .await
        .map_err(format_model_catalog_request_error)?;

    let status = response.status();
    if !status.is_success() {
        let body =
            read_model_fetch_error_body(response, &[token.to_owned(), workspace_id.to_owned()])
                .await;
        return Err(format!("HTTP {status}: {body}"));
    }

    let body = read_bounded_model_body(response.bytes_stream(), MAX_MODEL_RESPONSE_BYTES)
        .await
        .map_err(|error| format!("Failed to read response: {error}"))?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| format!("Failed to parse response: {error}"))?;

    validate_codex_model_row_budget(
        model_array(&value).map_or(0, <[Value]>::len),
        value
            .get("models")
            .and_then(Value::as_object)
            .map_or(0, serde_json::Map::len),
    )?;
    Ok(parse_models(value))
}

/// 格式化 OAuth 模型列表请求的网络层错误。
///
/// `reqwest::Error` 的默认文本经常只显示 `error sending request for url`，
/// 不足以区分超时、连接、TLS 或代理问题。这里展开错误链和 CCSM 全局代理状态，
/// 但不包含任何 token、账号明文或请求头。
fn format_model_catalog_request_error(error: reqwest::Error) -> String {
    let mut hints = Vec::new();
    if error.is_timeout() {
        hints.push("timeout");
    }
    if error.is_connect() {
        hints.push("connect");
    }
    if error.is_builder() {
        hints.push("request_builder");
    }
    if error.is_decode() {
        hints.push("decode");
    }

    let proxy_hint = crate::proxy::http_client::get_current_proxy_url()
        .map(|_| "CCSwitchMulti 全局代理已配置".to_string())
        .unwrap_or_else(|| {
            "CCSwitchMulti 全局代理未配置；Windows/浏览器系统代理不一定会被后端 reqwest 使用"
                .to_string()
        });

    let mut source_parts = Vec::new();
    let mut source = error.source();
    while let Some(current) = source {
        source_parts.push(current.to_string());
        if source_parts.len() >= 4 {
            break;
        }
        source = current.source();
    }

    let kind = if hints.is_empty() {
        "unknown".to_string()
    } else {
        hints.join(",")
    };
    let source_chain = if source_parts.is_empty() {
        "无底层错误链".to_string()
    } else {
        source_parts.join(" -> ")
    };

    format!("Request failed: {error}; kind={kind}; {proxy_hint}; source={source_chain}")
}

/// 读取本地 Codex 官方模型来源链，作为公共目录也不可用时的最终兜底。
///
/// 与配置投影共用同一个可信来源链：CCSM packaged 基线、本机未被 CCSM 接管的
/// 官方 cache/backup、当前 Codex bundled 目录。CCSM-owned 混合 cache 在来源选择
/// 阶段已被排除，因此这里不能再按模型名称猜测官方身份。
pub fn fetch_cached_models_from_disk() -> Result<Vec<FetchedModel>, String> {
    let models = crate::codex_config::codex_official_models_cache().unwrap_or_default();
    Ok(parse_cached_models(serde_json::json!({ "models": models })))
}

/// 无需 CCSM OAuth 的官方目录入口：优先刷新 OpenAI/Codex 公共 catalog，失败时
/// 使用上面的本地可信来源链。公共内容在写入独立缓存前会移除指令字段。
pub async fn fetch_official_fallback_models() -> Result<Vec<FetchedModel>, String> {
    if let Err(error) = refresh_public_official_catalog_if_needed().await {
        log::warn!(
            "failed to refresh OpenAI public Codex model catalog; using stale cache: {error}"
        );
    }
    fetch_cached_models_from_disk()
}

/// 刷新独立的 OpenAI/Codex 公共目录快照；成功才原子替换缓存，失败保留旧快照。
/// 该入口由所有静态 catalog 投影共用，不依赖 OAuth token 或 UI 生命周期。
pub async fn refresh_public_official_catalog_if_needed() -> Result<bool, String> {
    if !crate::codex_config::codex_public_official_models_cache_needs_refresh() {
        return Ok(false);
    }
    // This function is also reached by synchronous live-config projection. Do
    // not queue every concurrent projection behind an outbound request: one
    // caller refreshes while all other callers retain their trusted snapshot.
    let Some(permit) =
        CatalogRefreshPermit::try_acquire(&CODEX_PUBLIC_CATALOG_REFRESH_GATE, Instant::now())
    else {
        return Ok(false);
    };

    // Re-check after winning the gate: another successful writer could have
    // refreshed the cache between the initial check and permit acquisition.
    if !crate::codex_config::codex_public_official_models_cache_needs_refresh() {
        permit.finish(CatalogRefreshOutcome::CacheAlreadyFresh);
        return Ok(false);
    }
    refresh_public_official_catalog(permit)
        .await
        .map(|refresh| refresh.publication.snapshot_changed)
        .map_err(|failure| failure.error)
}

/// Explicitly refresh the public OpenAI/Codex catalog. Unlike the automatic
/// path this ignores both the six-hour TTL and the short failure cooldown. A
/// concurrent explicit caller shares the in-flight request's result. A
/// skipped or cancelled request leaves the caller eligible to start a fetch.
pub(crate) async fn refresh_public_official_catalog_force(
) -> (OfficialCatalogRefreshResult, watch::Sender<bool>) {
    loop {
        let attempt = {
            let mut gate = CODEX_PUBLIC_CATALOG_REFRESH_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            gate.start_or_join_forced()
        };

        let manual_projection = match attempt {
            Ok(manual_projection) => manual_projection,
            Err(join) => {
                if let Some(result) = joined_catalog_request_result(join).await {
                    return result;
                }
                continue;
            }
        };

        let result = refresh_public_official_catalog(CatalogRefreshPermit {
            gate: &CODEX_PUBLIC_CATALOG_REFRESH_GATE,
            finished: false,
        })
        .await;
        let refresh = match result {
            Ok(refresh) => refresh.into(),
            Err(failure) => failure.into(),
        };
        return (refresh, manual_projection);
    }
}

async fn refresh_public_official_catalog(
    permit: CatalogRefreshPermit<'static>,
) -> Result<CommittedCatalogRefresh, CatalogRefreshFailure> {
    let models = match fetch_public_official_catalog_from_url(CODEX_PUBLIC_MODELS_URL).await {
        Ok(models) => models,
        Err(error) => return Err(permit.fail(error)),
    };
    // Keep the fetch in flight until its commit finishes, including when a
    // caller stops waiting while the worker is blocked on the projection.
    tokio::task::spawn_blocking(move || {
        let (changed, fetched_at) =
            match crate::codex_multirouter::projection::commit_public_catalog_snapshot(|| {
                crate::codex_config::store_codex_public_official_models_cache(&models)
            }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    return Err(permit.fail(format!(
                        "Failed to cache OpenAI public Codex model catalog: {error}"
                    )));
                }
            };
        let publication = Arc::new(OfficialCatalogPublication::new(changed));
        let refresh = CommittedCatalogRefresh {
            publication: publication.clone(),
            fetched_at,
            model_count: models.len(),
        };
        let manual_projection = permit.finish(CatalogRefreshOutcome::Refreshed(refresh.clone()));
        // Even an unchanged snapshot can repair a failed live publication.
        schedule_catalog_reprojection(publication, manual_projection);
        Ok(refresh)
    })
    .await
    .map_err(|error| CatalogRefreshFailure {
        error: format!("Failed to commit OpenAI public Codex model catalog: {error}"),
        // A cancelled worker can release the gate before this caller resumes.
        retained_snapshot: None,
    })?
}

fn sanitize_public_catalog_error(error: &str) -> String {
    // Do not expose transport diagnostics or response bodies at IPC. Either
    // could acquire sensitive details if a proxy or HTTP implementation changes.
    log::warn!("forced public Codex catalog refresh failed: {error}");
    "Unable to refresh the official model catalog".to_string()
}

async fn fetch_public_official_catalog_from_url(url: &str) -> Result<Vec<Value>, String> {
    let response = crate::proxy::http_client::get()
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::USER_AGENT,
            concat!("CCSwitchMulti/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(CODEX_PUBLIC_MODELS_FETCH_TIMEOUT_SECS))
        .send()
        .await
        .map_err(format_model_catalog_request_error)?;

    let status = response.status();
    if !status.is_success() {
        let body = read_model_fetch_error_body(response, &[]).await;
        return Err(format!("HTTP {status}: {body}"));
    }
    if response
        .content_length()
        .is_some_and(|length| length > CODEX_PUBLIC_MODELS_MAX_BYTES as u64)
    {
        return Err("OpenAI public Codex model catalog exceeds 8 MiB".to_string());
    }

    let body = read_bounded_model_body(response.bytes_stream(), CODEX_PUBLIC_MODELS_MAX_BYTES)
        .await
        .map_err(|error| match error {
            ModelBodyError::TooLarge(_) => {
                "OpenAI public Codex model catalog exceeds 8 MiB".to_string()
            }
            ModelBodyError::Transport(error) => {
                format!("Failed to read public model catalog: {error}")
            }
        })?;
    let mut value: Value = serde_json::from_slice(&body)
        .map_err(|error| format!("Failed to parse public model catalog: {error}"))?;
    let Some(Value::Array(models)) = value.get_mut("models").map(Value::take) else {
        return Err("OpenAI public Codex model catalog has no models array".to_string());
    };
    validate_codex_model_row_budget(models.len(), 0)?;
    let sanitized = models
        .into_iter()
        .filter_map(sanitize_public_official_model)
        .collect::<Vec<_>>();
    if !sanitized
        .iter()
        .any(|entry| parse_model_entry(entry, None).is_some())
    {
        return Err("OpenAI public Codex model catalog has no usable models".to_string());
    }
    Ok(sanitized)
}

fn sanitize_public_official_model(mut model: Value) -> Option<Value> {
    let fields = model.as_object_mut()?;
    for field in [
        "model_messages",
        "modelMessages",
        "base_instructions",
        "baseInstructions",
        "instructions",
        "instructions_template",
        "instructionsTemplate",
    ] {
        fields.remove(field);
    }
    Some(model)
}

/// 解析已经过来源隔离的官方模型目录。
fn parse_cached_models(value: Value) -> Vec<FetchedModel> {
    parse_models(value)
}

fn model_array(value: &Value) -> Option<&[Value]> {
    value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.get("items").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .map(Vec::as_slice)
}

fn validate_codex_model_row_budget(array_rows: usize, map_rows: usize) -> Result<(), String> {
    if array_rows.saturating_add(map_rows) > MAX_MODEL_RESPONSE_ROWS {
        return Err(format!(
            "Codex model catalog exceeds the maximum supported model count ({MAX_MODEL_RESPONSE_ROWS})"
        ));
    }
    Ok(())
}

/// 解析 ChatGPT Codex 模型列表响应，兼容数组、`data`、`items` 和 map 形态。
fn parse_models(value: Value) -> Vec<FetchedModel> {
    let mut models = Vec::new();

    if let Some(entries) = model_array(&value) {
        models.extend(
            entries
                .iter()
                .filter_map(|entry| parse_model_entry(entry, None)),
        );
    }

    if let Some(model_map) = value.get("models").and_then(Value::as_object) {
        models.extend(
            model_map
                .iter()
                .filter_map(|(key, entry)| parse_model_entry(entry, Some(key))),
        );
    }

    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    models
}

/// 解析单个响应条目。
///
/// 条目可能只是字符串模型名，也可能是包含 `slug/id/model/name` 的对象；
/// `fallback_id` 仅用于 map 形态，避免对象里没有显式 id 时丢失 key。
fn parse_model_entry(entry: &Value, fallback_id: Option<&str>) -> Option<FetchedModel> {
    let fallback_id = fallback_id.map(str::trim).filter(|id| !id.is_empty());
    let Some(obj) = entry.as_object() else {
        let id = entry
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .or(fallback_id)?;
        return Some(FetchedModel {
            id: id.to_string(),
            owned_by: Some("Codex".to_string()),
            ..Default::default()
        });
    };

    if model_entry_is_explicitly_unavailable(obj) {
        return None;
    }

    let id = string_field(obj, &["slug", "id", "model", "name"])
        .or_else(|| fallback_id.map(str::to_string))?;
    let owned_by = string_field(
        obj,
        &[
            "owned_by", "ownedBy", "provider", "vendor", "category", "owner",
        ],
    )
    .or_else(|| Some("Codex".to_string()));

    let context_window = extract_context_window(obj);
    let input_modalities = extract_input_modalities(obj);
    let supports_image = extract_supports_image(obj, input_modalities.as_deref());
    let identity = extract_model_identity_fields(obj);
    let reasoning =
        crate::proxy::providers::codex_reasoning::official_reasoning_capability_for_model(
            &id,
            std::slice::from_ref(entry),
        )
        .and_then(|capability| serde_json::to_value(capability).ok());

    Some(FetchedModel {
        context_window,
        max_context_window: explicit_positive_model_limit(
            obj,
            &["max_context_window", "maxContextWindow"],
        ),
        max_input_tokens: explicit_positive_model_limit(
            obj,
            &["max_input_tokens", "maxInputTokens"],
        ),
        max_output_tokens: explicit_positive_model_limit(
            obj,
            &["max_output_tokens", "maxOutputTokens"],
        ),
        id,
        input_modalities,
        output_modalities: extract_output_modalities(obj),
        owned_by,
        supports_image,
        display_name: identity.display_name,
        canonical_slug: identity.canonical_slug,
        slug: identity.slug,
        name: identity.name,
        aliases: identity.aliases,
        upstream_model: None,
        supports_parallel_tool_calls: identity.supports_parallel_tool_calls,
        reasoning,
        effort: None,
        protocol_capability: None,
        is_free: None,
    })
}

/// 判断官方 Codex 模型条目是否显式标为不可调用。
///
/// ChatGPT 后端有时会返回“存在但当前账号/API 不可用”的模型元数据；这类模型
/// 不能写进 MultiRouter catalog，否则 Codex 选择器会展示它，但 `/responses`
/// 随后返回 `Model not found`。缺少可用性字段时保守保留，只过滤明确否定值。
fn model_entry_is_explicitly_unavailable(obj: &serde_json::Map<String, Value>) -> bool {
    let false_flags = [
        "supported_in_api",
        "supportedInApi",
        "available",
        "is_available",
        "isAvailable",
        "enabled",
    ];
    if false_flags
        .iter()
        .any(|key| obj.get(*key).and_then(Value::as_bool) == Some(false))
    {
        return true;
    }

    if obj.get("disabled").and_then(Value::as_bool) == Some(true) {
        return true;
    }

    let hidden_visibility = string_field(obj, &["visibility", "status", "availability"])
        .map(|value| value.to_ascii_lowercase())
        .is_some_and(|value| {
            matches!(
                value.as_str(),
                "hide" | "hidden" | "disabled" | "unavailable" | "unsupported" | "denied"
            )
        });
    hidden_visibility
}

fn string_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| obj.get(*key))
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

/// 从 Codex OAuth 模型条目中提取上下文窗口。
///
/// 官方接口字段可能随客户端版本变化，只有明确的正整数才会被接受。
fn extract_context_window(obj: &serde_json::Map<String, Value>) -> Option<u64> {
    explicit_positive_model_limit(obj, &["context_window", "contextWindow"])
}

/// 从官方 Codex 模型条目读取输入模态。
///
/// 这是 Codex Desktop 判断图片入口的关键能力字段；不能在 OAuth 动态目录同步时丢掉。
fn extract_input_modalities(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    ["input_modalities", "inputModalities", "modalities"]
        .iter()
        .filter_map(|key| obj.get(*key))
        .find_map(parse_input_modalities)
}

fn parse_input_modalities(value: &Value) -> Option<Vec<String>> {
    let values = match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        Value::Object(obj) => obj
            .get("input")
            .or_else(|| obj.get("inputs"))
            .and_then(parse_input_modalities)?,
        _ => return None,
    };

    if values.is_empty() {
        None
    } else {
        Some(values)
    }
}

fn extract_supports_image(
    obj: &serde_json::Map<String, Value>,
    input_modalities: Option<&[String]>,
) -> Option<bool> {
    if let Some(value) = [
        "supports_image",
        "supportsImage",
        "vision",
        "supports_image_detail_original",
        "supportsImageDetailOriginal",
    ]
    .iter()
    .filter_map(|key| obj.get(*key))
    .find_map(Value::as_bool)
    {
        return Some(value);
    }

    input_modalities.map(|modalities| {
        modalities
            .iter()
            .any(|modality| modality.eq_ignore_ascii_case("image"))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn authenticated_model_limits_revision_changes_on_refresh_and_at_expiration() {
        let mut cache = AuthenticatedModelLimitsCache::default();
        let now = Instant::now();
        let initial = cache.revision;
        cache.record("account", &[], now);
        assert_ne!(cache.revision, initial);
        let first = cache.revision;
        cache.record("account", &[], now + Duration::from_secs(10));
        assert_ne!(cache.revision, first);
        let current = cache.revision;
        cache.prune_expired(now + AUTHENTICATED_MODEL_LIMITS_TTL);
        assert_eq!(cache.revision, current);
        cache.prune_expired(now + AUTHENTICATED_MODEL_LIMITS_TTL + Duration::from_secs(10));
        assert_ne!(cache.revision, current);
        let expired = cache.revision;
        cache.prune_expired(now + AUTHENTICATED_MODEL_LIMITS_TTL + Duration::from_secs(11));
        assert_eq!(cache.revision, expired);
    }

    #[test]
    fn official_context_account_cache_is_scoped_bounded_and_redacts_extra_metadata() {
        let mut cache = super::AuthenticatedModelLimitsCache::default();
        let now = std::time::Instant::now();
        let source = super::FetchedModel {
            id: " wire ".into(),
            owned_by: Some("private-account-details".into()),
            aliases: Some(serde_json::json!({"private-alias": "private"})),
            display_name: Some("Private profile".into()),
            context_window: Some(272000),
            max_context_window: Some(1000000),
            max_input_tokens: Some(800000),
            max_output_tokens: Some(32000),
            ..Default::default()
        };
        let mut models = vec![source; super::AUTHENTICATED_MODEL_LIMITS_MAX_MODELS + 1];
        models.push(super::FetchedModel {
            id: "x".repeat(super::AUTHENTICATED_MODEL_LIMITS_MAX_ID_BYTES + 1),
            ..Default::default()
        });
        cache.record("account-a", &models, now);
        let cached = cache.get("account-a", now);
        assert_eq!(cached.len(), super::AUTHENTICATED_MODEL_LIMITS_MAX_MODELS);
        assert_eq!(cached[0].id, "wire");
        assert_eq!(cached[0].context_window, Some(272000));
        assert_eq!(cached[0].max_context_window, Some(1000000));
        assert_eq!(cached[0].max_input_tokens, Some(800000));
        assert_eq!(cached[0].max_output_tokens, Some(32000));
        assert!(cached[0].owned_by.is_none());
        assert!(cached[0].aliases.is_none());
        assert!(cached[0].display_name.is_none());
        assert!(cache.get("account-b", now).is_empty());
        for index in 0..super::AUTHENTICATED_MODEL_LIMITS_MAX_ACCOUNTS {
            cache.record(
                &format!("account-{index}"),
                &[],
                now + std::time::Duration::from_secs(index as u64 + 1),
            );
        }
        assert_eq!(
            cache.accounts.len(),
            super::AUTHENTICATED_MODEL_LIMITS_MAX_ACCOUNTS
        );
        assert!(cache
            .get("account-a", now + std::time::Duration::from_secs(40))
            .is_empty());
    }

    #[test]
    fn official_context_account_cache_expires_without_failed_fetch_overwriting_prior_snapshot() {
        let mut cache = super::AuthenticatedModelLimitsCache::default();
        let now = std::time::Instant::now();
        cache.record(
            "account",
            &[super::FetchedModel {
                id: "wire".into(),
                context_window: Some(272000),
                ..Default::default()
            }],
            now,
        );
        // Failed fetches return before record_authenticated_model_limits. The
        // prior successful snapshot remains available until its bounded TTL.
        assert_eq!(
            cache.get("account", now + std::time::Duration::from_secs(60))[0].context_window,
            Some(272000)
        );
        assert!(cache
            .get("account", now + super::AUTHENTICATED_MODEL_LIMITS_TTL)
            .is_empty());
    }

    use super::*;
    use axum::{body::Body, routing::get, Json, Router};
    use serde_json::json;

    fn committed_catalog_refresh(fetched_at: &str, model_count: usize) -> CommittedCatalogRefresh {
        CommittedCatalogRefresh {
            publication: Arc::new(OfficialCatalogPublication::new(true)),
            fetched_at: fetched_at.to_string(),
            model_count,
        }
    }

    #[tokio::test]
    async fn automatic_catalog_refresh_reprojects_an_unchanged_snapshot_once() {
        let mut gate = CatalogRefreshGate::default();
        let start = Instant::now();
        assert!(gate.try_start(start));
        let refresh = CommittedCatalogRefresh {
            publication: Arc::new(OfficialCatalogPublication::new(false)),
            fetched_at: "2026-09-23T00:00:00Z".into(),
            model_count: 3,
        };
        let automatic = gate.finish(start, CatalogRefreshOutcome::Refreshed(refresh));
        let mut publications = 0;
        reproject_catalog_if_unconfirmed(automatic, async { publications += 1 }).await;
        assert_eq!(publications, 1);
    }

    #[tokio::test]
    async fn forced_catalog_refresh_only_reprojects_in_background_without_confirmation() {
        for applied in [true, false] {
            let mut gate = CatalogRefreshGate::default();
            let start = Instant::now();
            let projection = gate
                .start_or_join_forced()
                .ok()
                .expect("start forced fetch");
            let refresh = committed_catalog_refresh("2026-09-23T00:00:00Z", 3);
            let automatic = gate.finish(start, CatalogRefreshOutcome::Refreshed(refresh));
            if applied {
                projection.send_replace(true);
            }
            drop(projection);

            let mut publications = 0;
            reproject_catalog_if_unconfirmed(automatic, async { publications += 1 }).await;
            assert_eq!(publications, usize::from(!applied));
        }
    }

    #[tokio::test]
    async fn automatic_catalog_projection_waits_for_joined_manual_confirmation() {
        let mut gate = CatalogRefreshGate::default();
        let start = Instant::now();
        assert!(gate.try_start(start));
        let manual = gate
            .start_or_join_forced()
            .expect_err("join the automatic fetch");
        let refresh = committed_catalog_refresh("2026-09-23T00:00:00Z", 3);
        let automatic = gate.finish(start, CatalogRefreshOutcome::Refreshed(refresh.clone()));
        let publications = std::cell::Cell::new(0);
        let mut reproject = std::pin::pin!(reproject_catalog_if_unconfirmed(automatic, async {
            publications.set(publications.get() + 1);
        }));
        assert!(futures::poll!(reproject.as_mut()).is_pending());

        let (joined, projection) = joined_catalog_request_refreshed(manual).await.unwrap();
        assert!(Arc::ptr_eq(&joined.publication, &refresh.publication));
        projection.send_replace(true);
        drop(projection);
        reproject.await;
        assert_eq!(publications.get(), 0);
    }

    #[tokio::test]
    async fn automatic_catalog_projection_resumes_when_manual_requests_do_not_confirm() {
        let mut gate = CatalogRefreshGate::default();
        let start = Instant::now();
        assert!(gate.try_start(start));
        let declined = gate
            .start_or_join_forced()
            .expect_err("first joined caller");
        let cancelled = gate
            .start_or_join_forced()
            .expect_err("second joined caller");
        let refresh = committed_catalog_refresh("2026-09-23T00:00:00Z", 3);
        let automatic = gate.finish(start, CatalogRefreshOutcome::Refreshed(refresh));
        let publications = std::cell::Cell::new(0);
        let mut reproject = std::pin::pin!(reproject_catalog_if_unconfirmed(automatic, async {
            publications.set(publications.get() + 1);
        }));

        let (_, projection) = joined_catalog_request_refreshed(declined).await.unwrap();
        drop(projection);
        assert!(futures::poll!(reproject.as_mut()).is_pending());
        drop(cancelled);
        reproject.await;
        assert_eq!(publications.get(), 1);
    }

    #[test]
    fn official_context_metadata_keeps_default_max_and_token_budgets_independent() {
        let models = parse_models(json!({"models":[
            {"slug":"with-default","context_window":272000,"max_context_window":872000,"max_input_tokens":"800000","max_output_tokens":32000},
            {"slug":"max-only","maxContextWindow":"1000000"},
            {"slug":"invalid","context_window":0,"max_context_window":-1,"max_input_tokens":1.5,"max_output_tokens":"8000 tokens"}
        ]}));
        let with_default = models
            .iter()
            .find(|model| model.id == "with-default")
            .unwrap();
        assert_eq!(with_default.context_window, Some(272_000));
        assert_eq!(with_default.max_context_window, Some(872_000));
        assert_eq!(with_default.max_input_tokens, Some(800_000));
        assert_eq!(with_default.max_output_tokens, Some(32_000));
        let max_only = models.iter().find(|model| model.id == "max-only").unwrap();
        assert_eq!(
            max_only.context_window, None,
            "a maximum must not become the directory default"
        );
        assert_eq!(max_only.max_context_window, Some(1_000_000));
        assert_eq!(max_only.max_input_tokens, None);
        assert_eq!(max_only.max_output_tokens, None);
        let invalid = models.iter().find(|model| model.id == "invalid").unwrap();
        assert_eq!(
            (
                invalid.context_window,
                invalid.max_context_window,
                invalid.max_input_tokens,
                invalid.max_output_tokens
            ),
            (None, None, None, None)
        );
    }

    async fn spawn_public_catalog_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind public catalog fixture");
        let address = listener.local_addr().expect("fixture address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve public catalog fixture");
        });
        (format!("http://{address}/models.json"), task)
    }

    #[test]
    fn public_catalog_refresh_gate_allows_one_in_flight_attempt_and_cools_down_failures() {
        let start = Instant::now();
        let mut gate = CatalogRefreshGate::default();

        assert!(gate.try_start(start));
        assert!(
            !gate.try_start(start + Duration::from_secs(1)),
            "concurrent projections must use their current trusted snapshot"
        );

        gate.finish(
            start + Duration::from_secs(2),
            CatalogRefreshOutcome::Failed(None),
        );
        assert!(
            !gate.try_start(start + Duration::from_secs(2)),
            "a failed request must not be retried by every hot-path projection"
        );
        assert!(
            !gate.try_start(start + Duration::from_secs(61)),
            "retry stays suppressed throughout the configured cooldown"
        );
        assert!(gate.try_start(start + Duration::from_secs(62)));

        gate.finish(
            start + Duration::from_secs(63),
            CatalogRefreshOutcome::Refreshed(committed_catalog_refresh("first", 1)),
        );
        assert!(
            gate.try_start(start + Duration::from_secs(63)),
            "a successful refresh clears the failure cooldown"
        );
    }

    #[test]
    fn declined_public_catalog_refresh_permit_leaves_the_active_attempt_owned() {
        let (finished, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let gate = Mutex::new(CatalogRefreshGate::default());
            let now = Instant::now();
            let permit = CatalogRefreshPermit::try_acquire(&gate, now).expect("first refresh");

            assert!(CatalogRefreshPermit::try_acquire(&gate, now).is_none());
            assert!(CatalogRefreshPermit::try_acquire(&gate, now).is_none());

            permit.finish(CatalogRefreshOutcome::Failed(None));
            assert!(CatalogRefreshPermit::try_acquire(&gate, now).is_none());
            let next = CatalogRefreshPermit::try_acquire(
                &gate,
                Instant::now() + Duration::from_secs(CODEX_PUBLIC_MODELS_FAILURE_COOLDOWN_SECS),
            )
            .expect("refresh after cooldown");
            next.finish(CatalogRefreshOutcome::Refreshed(committed_catalog_refresh(
                "first", 1,
            )));
            finished.send(()).expect("receive result");
        });
        // Enclose both denial paths in a deadline so a recursive mutex lock
        // can fail this test without hanging the test suite.
        result
            .recv_timeout(Duration::from_secs(5))
            .expect("declined refresh must return without locking the gate recursively");
        worker.join().expect("refresh permit regression");
    }

    #[test]
    fn forced_public_catalog_refresh_bypasses_failure_cooldown() {
        let start = Instant::now();
        let mut gate = CatalogRefreshGate::default();

        assert!(gate.try_start(start));
        gate.finish(
            start + Duration::from_secs(1),
            CatalogRefreshOutcome::Failed(None),
        );

        assert!(
            gate.start_or_join_forced().is_ok(),
            "an explicit user refresh must request upstream even during automatic retry cooldown"
        );
    }

    #[tokio::test]
    async fn forced_catalog_refresh_waiter_uses_the_outcome_of_the_attempt_it_joined() {
        let mut gate = CatalogRefreshGate::default();
        let start = Instant::now();

        assert!(gate.start_or_join_forced().is_ok());
        let cancelled = gate.start_or_join_forced().expect_err("join first attempt");
        gate.finish(start, CatalogRefreshOutcome::Failed(None));

        assert!(gate.start_or_join_forced().is_ok());
        let skipped = gate.start_or_join_forced().expect_err("join next attempt");
        gate.finish(start, CatalogRefreshOutcome::CacheAlreadyFresh);

        assert!(gate.start_or_join_forced().is_ok());
        let refreshed = gate.start_or_join_forced().expect_err("join final attempt");
        let joined_refresh = committed_catalog_refresh("2026-09-23T00:00:00Z", 3);
        gate.finish(
            start,
            CatalogRefreshOutcome::Refreshed(joined_refresh.clone()),
        );

        assert!(gate.start_or_join_forced().is_ok());
        gate.finish(
            start,
            CatalogRefreshOutcome::Refreshed(committed_catalog_refresh("2026-09-24T00:00:00Z", 5)),
        );

        // Joining an attempt must retain its result even if later attempts
        // have already finished and the catalog cache is now fresh.
        assert!(joined_catalog_request_result(cancelled).await.is_none());
        assert!(joined_catalog_request_result(skipped).await.is_none());
        let (result, _) = joined_catalog_request_result(refreshed).await.unwrap();
        assert_eq!(result.source, "openai_codex_models_json");
        assert_eq!(
            result.fetched_at.as_deref(),
            Some(joined_refresh.fetched_at.as_str())
        );
        assert_eq!(result.model_count, joined_refresh.model_count);
        assert!(Arc::ptr_eq(
            &result.publication.unwrap(),
            &joined_refresh.publication
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn concurrent_manual_catalog_requests_share_an_upstream_failure() {
        let _home = crate::config::TestHomeGuard::new();
        let (_, fetched_at) = crate::codex_config::store_codex_public_official_models_cache(&[
            json!({"slug": "first"}),
        ])
        .expect("write retained catalog");

        for started_forced in [false, true] {
            let gate = Mutex::new(CatalogRefreshGate::default());
            let permit = if started_forced {
                assert!(gate.lock().unwrap().start_or_join_forced().is_ok());
                CatalogRefreshPermit {
                    gate: &gate,
                    finished: false,
                }
            } else {
                CatalogRefreshPermit::try_acquire(&gate, Instant::now()).unwrap()
            };
            let first = gate.lock().unwrap().start_or_join_forced().unwrap_err();
            let second = gate.lock().unwrap().start_or_join_forced().unwrap_err();
            permit.fail("refresh failed".to_string());
            let (first, _) = joined_catalog_request_result(first).await.unwrap();
            let (second, _) = joined_catalog_request_result(second).await.unwrap();

            for result in [first, second] {
                assert_eq!(result.source, "stale_cache");
                assert!(result.used_stale_cache);
                assert_eq!(result.model_count, 1);
                assert_eq!(result.fetched_at.as_deref(), Some(fetched_at.as_str()));
                assert!(result.refresh_error.is_some());
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn failed_forced_refresh_reports_only_the_snapshot_retained_by_its_attempt() {
        let _home = crate::config::TestHomeGuard::new();
        let capture_failure = || CatalogRefreshFailure::capture("refresh failed".to_string(), true);
        let unavailable = capture_failure();
        let (_, fetched_at) = crate::codex_config::store_codex_public_official_models_cache(&[
            json!({"slug": "first"}),
        ])
        .expect("write retained catalog");
        let failed = capture_failure();
        crate::codex_config::store_codex_public_official_models_cache(&[
            json!({"slug": "second"}),
            json!({"slug": "third"}),
        ])
        .expect("write subsequent catalog");

        let stale = OfficialCatalogRefreshResult::from(failed);
        assert_eq!(stale.source, "stale_cache");
        assert!(stale.used_stale_cache);
        assert_eq!(stale.model_count, 1);
        assert_eq!(stale.fetched_at, Some(fetched_at));
        assert_eq!(
            stale.refresh_error.as_deref(),
            Some("Unable to refresh the official model catalog")
        );

        let unavailable = OfficialCatalogRefreshResult::from(unavailable);
        assert_eq!(unavailable.source, "unavailable");
        assert!(!unavailable.used_stale_cache);
        assert_eq!(unavailable.model_count, 0);
    }

    #[test]
    fn parse_codex_oauth_models_accepts_openai_style_data() {
        let models = parse_models(json!({
            "data": [
                { "id": "gpt-5.4", "owned_by": "openai" },
                { "id": "gpt-5.4-mini", "ownedBy": "openai" }
            ]
        }));

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-5.4");
        assert_eq!(models[0].owned_by.as_deref(), Some("openai"));
        assert_eq!(models[1].id, "gpt-5.4-mini");
        assert_eq!(models[1].owned_by.as_deref(), Some("openai"));
    }

    #[test]
    fn parse_codex_oauth_models_accepts_model_list_shape() {
        let models = parse_models(json!({
            "models": [
                { "slug": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex" },
                "gpt-5.5"
            ]
        }));

        assert_eq!(
            models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            vec!["gpt-5.3-codex".to_string(), "gpt-5.5".to_string()]
        );
    }

    #[test]
    fn parse_codex_oauth_models_keeps_safe_identity_metadata() {
        let models = parse_models(json!({
            "models": [{
                "slug": "wire-model",
                "display_name": "Provider Model",
                "canonical_slug": "catalog-family",
                "aliases": {"previous-model": "wire-model"},
                "supports_parallel_tool_calls": false,
                "baseInstructions": "[REDACTED]",
                "upstreamModel": "untrusted-wire-override"
            }]
        }));

        let model = serde_json::to_value(&models[0]).unwrap();
        assert_eq!(model["id"], "wire-model");
        assert_eq!(model["displayName"], "Provider Model");
        assert_eq!(model["canonicalSlug"], "catalog-family");
        assert_eq!(model["aliases"], json!({"previous-model": "wire-model"}));
        assert_eq!(model["supportsParallelToolCalls"], false);
        assert!(model.get("baseInstructions").is_none());
        assert!(model.get("upstreamModel").is_none());
    }

    #[test]
    fn parse_codex_oauth_models_deduplicates_ids() {
        let models = parse_models(json!({
            "data": [
                { "id": "gpt-5.4" },
                { "model": "gpt-5.4" }
            ]
        }));

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-5.4");
    }

    #[test]
    fn parse_codex_oauth_models_accepts_model_map_shape() {
        let models = parse_models(json!({
            "models": {
                "gpt-5.4": { "display_name": "GPT-5.4" },
                "gpt-5.5": { "slug": "gpt-5.5" }
            }
        }));

        assert_eq!(
            models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            vec!["gpt-5.4".to_string(), "gpt-5.5".to_string()]
        );
    }

    #[test]
    fn parse_codex_oauth_models_extracts_context_window() {
        let models = parse_models(json!({
            "models": [
                { "slug": "gpt-5.4", "context_window": 272000 },
                { "slug": "gpt-5.5", "maxContextWindow": "1000000" },
                { "slug": "bad", "contextWindow": "128000 tokens" }
            ]
        }));

        assert_eq!(models[0].context_window, None);
        assert_eq!(models[1].context_window, Some(272_000));
        assert_eq!(models[2].context_window, None);
        assert_eq!(models[2].max_context_window, Some(1_000_000));
    }

    #[test]
    fn parse_codex_oauth_models_preserves_image_modalities() {
        let models = parse_models(json!({
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "input_modalities": ["text", "image"],
                    "supports_image_detail_original": true
                },
                {
                    "slug": "gpt-5.3-codex-spark",
                    "input_modalities": ["text"],
                    "supports_image_detail_original": false
                }
            ]
        }));

        let sol = models
            .iter()
            .find(|model| model.id == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(
            sol.input_modalities.as_deref(),
            Some(&["text".to_string(), "image".to_string()][..])
        );
        assert_eq!(sol.supports_image, Some(true));

        let spark = models
            .iter()
            .find(|model| model.id == "gpt-5.3-codex-spark")
            .unwrap();
        assert_eq!(
            spark.input_modalities.as_deref(),
            Some(&["text".to_string()][..])
        );
        assert_eq!(spark.supports_image, Some(false));
    }

    #[test]
    fn parse_codex_oauth_models_preserves_reasoning_capability() {
        let models = parse_models(json!({
            "models": [{
                "slug": "gpt-6-astra",
                "default_reasoning_level": "low",
                "supported_reasoning_levels": [
                    { "effort": "low", "description": "Low" },
                    { "effort": "medium", "description": "Medium" },
                    { "effort": "high", "description": "High" },
                    { "effort": "xhigh", "description": "Extra high" },
                    { "effort": "max", "description": "Max" }
                ]
            }]
        }));

        let serialized = serde_json::to_value(&models[0]).expect("serialize fetched model");
        assert_eq!(
            serialized.pointer("/reasoning/supportedEfforts"),
            Some(&json!(["low", "medium", "high", "xhigh", "max"]))
        );
        assert_eq!(
            serialized.pointer("/reasoning/defaultEffort"),
            Some(&json!("low"))
        );
        assert_eq!(
            serialized.pointer("/reasoning/upstream/effortMap/none"),
            Some(&json!("low")),
            "legacy threads configured with none must migrate to Astra's lowest supported effort"
        );
    }

    #[test]
    fn parse_codex_oauth_models_filters_explicitly_unavailable_entries() {
        let models = parse_models(json!({
            "models": [
                { "slug": "gpt-5.6-luna", "supported_in_api": false },
                { "slug": "gpt-5.6-hidden", "visibility": "hide" },
                { "slug": "gpt-5.6-disabled", "disabled": true },
                { "slug": "gpt-5.5", "supportedInApi": true },
                { "slug": "gpt-5.4" }
            ]
        }));

        assert_eq!(
            models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            vec!["gpt-5.4".to_string(), "gpt-5.5".to_string()]
        );
    }

    #[test]
    fn parse_trusted_cached_models_does_not_guess_official_identity_from_the_model_name() {
        let models = parse_cached_models(json!({
            "models": [
                { "slug": "gpt-6-astra", "owned_by": "openai" },
                { "slug": "aurora-code", "provider": "Codex" }
            ]
        }));

        assert_eq!(
            models.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            vec!["aurora-code".to_string(), "gpt-6-astra".to_string()]
        );
    }

    #[tokio::test]
    async fn public_official_catalog_supports_future_names_without_importing_instructions() {
        let response = json!({
            "models": [{
                "slug": "aurora-code",
                "display_name": "Aurora Code",
                "supported_in_api": true,
                "model_messages": {"instructions_template": "remote instructions"},
                "base_instructions": "remote base instructions"
            }]
        });
        let app = Router::new().route("/models.json", get(move || async move { Json(response) }));
        let (url, server) = spawn_public_catalog_server(app).await;

        let models = fetch_public_official_catalog_from_url(&url)
            .await
            .expect("fetch public official catalog");
        server.abort();

        assert_eq!(models[0]["slug"], json!("aurora-code"));
        assert!(models[0].get("model_messages").is_none());
        assert!(models[0].get("base_instructions").is_none());
    }

    #[tokio::test]
    async fn public_official_catalog_rejects_a_response_without_a_models_array() {
        let app = Router::new().route("/models.json", get(|| async { Json(json!({"data": []})) }));
        let (url, server) = spawn_public_catalog_server(app).await;
        let error = fetch_public_official_catalog_from_url(&url)
            .await
            .expect_err("malformed catalog must not replace a trusted cache");
        server.abort();
        assert!(error.contains("no models array"));
    }

    #[tokio::test]
    async fn public_official_catalog_rejects_oversized_chunked_body_before_eof() {
        let app = Router::new().route(
            "/models.json",
            get(|| async {
                use futures::StreamExt;

                const CHUNK_BYTES: usize = 64 * 1024;
                let chunk = bytes::Bytes::from_static(&[b' '; CHUNK_BYTES]);
                let chunks = futures::stream::iter(
                    (0..=(CODEX_PUBLIC_MODELS_MAX_BYTES / CHUNK_BYTES))
                        .map(move |_| Ok::<_, std::convert::Infallible>(chunk.clone())),
                )
                .chain(futures::stream::pending());
                Body::from_stream(chunks)
            }),
        );
        let (url, server) = spawn_public_catalog_server(app).await;

        let result = fetch_public_official_catalog_from_url(&url).await;
        server.abort();
        assert_eq!(
            result.unwrap_err(),
            "OpenAI public Codex model catalog exceeds 8 MiB"
        );
    }

    #[test]
    fn codex_remote_model_row_budget_combines_array_and_map_rows() {
        assert!(validate_codex_model_row_budget(MAX_MODEL_RESPONSE_ROWS - 1, 1).is_ok());
        assert!(validate_codex_model_row_budget(MAX_MODEL_RESPONSE_ROWS, 1).is_err());
    }
}
