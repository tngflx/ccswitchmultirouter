use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::app_config::AppType;
use crate::codex_multirouter::catalog::{
    catalog_models, lookup_catalog_model, read_catalog, CatalogModelIndex, CatalogModelLookup,
};
use crate::codex_multirouter::compiler::{
    declared_reasoning_summary_field, REASONING_SUMMARY_PICKER_FIELDS,
};
use crate::codex_multirouter::projection::{CodexRoutingProjectionArtifact, ProjectionReadBack};
use crate::codex_subagent_profiles::{
    compile_subagent_v2_profiles, deepseek_role_identity_for_model, deepseek_role_models_match,
    initialize_legacy_subagent_v2, normalize_profile_key, parse_persisted_subagent_v2,
    parse_persisted_subagent_v2_tolerant, render_generated_role_toml,
    subagent_governance_instructions, CatalogModel as SubagentCatalogModel,
    CodexSubagentProfileConfig, CompileError as SubagentCompileError,
    CompileOutput as SubagentCompileOutput, CompileRequest as SubagentCompileRequest,
    DiagnosticReasonCode as SubagentDiagnosticReasonCode, InputModality as SubagentInputModality,
    ModelReasoningEffort as SubagentReasoningEffort, ParsedProfileEntry,
    ProfileStatusCode as SubagentProfileStatusCode, ProviderKind as SubagentProviderKind,
    ReasoningRuntimePolicy as SubagentReasoningRuntimePolicy,
    SubagentVersion as ProfileSubagentVersion,
};
use crate::config::{
    atomic_write, delete_file, get_home_dir, path_is_within, read_json_file,
    sanitize_provider_name, write_json_file, write_text_file,
};
use crate::database::Database;
use crate::error::AppError;
use crate::file_revision::FileRevision;
use crate::model_capabilities::{
    codex_catalog_capabilities_are_text_only, codex_catalog_model_capabilities,
    image_input_capability_from_modalities, ImageInputCapability,
};
use crate::provider::Provider;
use crate::proxy::providers::codex_reasoning::{
    CodexReasoningEffort, ReasoningSupportKind, ResolvedSubagentReasoningCapability,
};
use crate::proxy::providers::{
    codex_route_target_provider_id_from_route, codex_route_uses_official_agent_backend,
    is_codex_official_provider, resolve_codex_primary_route_from_settings,
};
use crate::reasoning_capabilities::resolve_codex_model_capability_for_indexed_settings;
use crate::services::{provider::CodexCommonConfigEdit, ProviderService};
use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::State;
use toml_edit::{Array, DocumentMut, InlineTable, Item, TableLike};

pub const CC_SWITCH_CODEX_MODEL_PROVIDER_ID: &str = "custom";
/// Codex MultiRouter 专用的本地 provider id。
///
/// 普通第三方 Codex provider 继续使用 `custom` 桶；MultiRouter 使用稳定的
/// `codex_model_router_v2` 桶。Codex 候选列表由顶层 `model_catalog_json` 驱动，
/// provider id 主要影响历史/线程归属，不能随构建漂移。
pub const CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID: &str = "codex_model_router_v2";
pub const CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME: &str = "cc-switch-model-catalog.json";
const CODEX_CATALOG_REVISION_FIELD: &str = "ccSwitchModelCatalogRevision";
const CODEX_CATALOG_REVISION_COMMENT: &str = "# ccswitch-model-catalog-revision:";
/// Marker used when recent Codex clients reject an empty native model catalog.
const CODEX_EMPTY_CATALOG_REVISION_COMMENT: &str = "# ccswitch-empty-model-catalog-revision:";
const RETIRED_CODEX_RESPONSE_STORAGE_KEY: &str = "disable_response_storage";
/// CCSM 托管 Codex provider 的重试预算。
///
/// `request_max_retries` 只覆盖流建立前的传输/HTTP 5xx 重试；`error sending request`
/// 这类连接/构造失败必须允许 Codex 重试，否则网络短暂恢复后当前 turn 已经直接失败。
/// `stream_max_retries` 取 5，与 Codex 官方默认值对齐：CCSM 只在尚未向客户端发出
/// 语义事件时做透明 SSE 重连；一旦正文、reasoning 或工具事件已经交付，代理封死
/// 自身重放通道，把缺少 `response.completed` 的流错误交还 Codex。只有 Codex 拥有
/// session/turn 历史和工具执行状态，流已开始后的 sampling retry 必须由客户端负责。
/// 对可能已在途的响应体读取/超时错误，CCSM 仍映射为 429 + Retry-After，而 Codex
/// 的 provider retry policy 明确不重试 429，避免把未知结果的请求误归为普通断流。
pub(crate) const CODEX_MANAGED_REQUEST_MAX_RETRIES: u64 = 2;
pub(crate) const CODEX_MANAGED_STREAM_MAX_RETRIES: u64 = 5;
const CODEX_MODELS_CACHE_FILENAME: &str = "models_cache.json";
const CODEX_MODELS_CACHE_BACKUP_FILENAME: &str = "models_cache.cc-switch-backup.json";
const CODEX_PUBLIC_OFFICIAL_MODELS_CACHE_FILENAME: &str = "codex-official-models-cache.json";
const CODEX_PUBLIC_OFFICIAL_MODELS_CACHE_MAX_AGE_SECS: i64 = 6 * 60 * 60;
const CC_SWITCH_CODEX_MODELS_CACHE_ETAG: &str = "cc-switch-model-catalog";

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

// Cache only the expensive, selected-consumer probe. Template assembly and
// declared Desktop compatibility are cheap projections of current inputs and
// must not be frozen for the lifetime of this process.
#[cfg(not(test))]
static CODEX_CONSUMER_PROFILE_CACHE: Mutex<Option<CachedCodexConsumerProfile>> = Mutex::new(None);
const CODEX_CONSUMER_FAILURE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexExecutableStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    revision: Option<FileRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexConsumerKey {
    executable: PathBuf,
    executable_stamp: CodexExecutableStamp,
    package_stamps: Vec<(PathBuf, Option<CodexExecutableStamp>)>,
    home: PathBuf,
    codex_home: PathBuf,
    environment_codex_home: Option<PathBuf>,
    declared_desktop_version: Option<Vec<u32>>,
}

#[derive(Debug, Clone)]
struct DeclaredCodexRuntime {
    executable: PathBuf,
    desktop_version: Option<Vec<u32>>,
}

#[derive(Debug, Clone)]
struct CodexConsumerContext {
    key: Option<CodexConsumerKey>,
    // An unusable explicit declaration is not permission to borrow another
    // installation's executable or shared-cache parser shape.
    explicitly_declared: bool,
}

#[derive(Debug, Clone)]
struct CachedCodexConsumerProfile {
    key: CodexConsumerKey,
    bundled_models: Option<Vec<Value>>,
    attempted_at: std::time::Instant,
}

impl CachedCodexConsumerProfile {
    fn is_current(&self, key: &CodexConsumerKey, now: std::time::Instant) -> bool {
        &self.key == key
            && (self.bundled_models.is_some()
                || now.saturating_duration_since(self.attempted_at)
                    < CODEX_CONSUMER_FAILURE_RETRY_DELAY)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct OfficialModelsRevision {
    paths: OfficialModelsPaths,
    local: Option<FileRevision>,
    backup: Option<FileRevision>,
    public: Option<FileRevision>,
    #[cfg(not(test))]
    consumer: Option<(CodexConsumerKey, Option<std::time::Instant>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
struct OfficialModelsPaths {
    codex_home: PathBuf,
    public: PathBuf,
}

impl OfficialModelsPaths {
    fn current() -> Self {
        Self {
            codex_home: get_codex_config_dir(),
            public: codex_public_official_models_cache_path(),
        }
    }
}

type OfficialModelsSnapshot = (OfficialModelsRevision, Option<Arc<[Value]>>);
const OFFICIAL_MODELS_CACHE_CAPACITY: usize = 4;
static CODEX_OFFICIAL_MODELS_CACHE: Mutex<Vec<OfficialModelsSnapshot>> = Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    static OFFICIAL_MODELS_MERGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CODEX_CATALOG_PUBLICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CODEX_CONFIG_PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CODEX_PROVIDER_CLASSIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CODEX_PROJECTION_REASONING_DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn codex_catalog_publication_count() -> usize {
    CODEX_CATALOG_PUBLICATIONS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn codex_projection_input_work_counts() -> (usize, usize) {
    (
        CODEX_PROVIDER_CLASSIFICATIONS.with(std::cell::Cell::get),
        CODEX_PROJECTION_REASONING_DERIVATIONS.with(std::cell::Cell::get),
    )
}

type CachedCodexRuntimeDeclaration = (PathBuf, Option<FileRevision>, Option<DeclaredCodexRuntime>);

static CODEX_RUNTIME_DECLARATION_CACHE: Mutex<Option<CachedCodexRuntimeDeclaration>> =
    Mutex::new(None);

/// Top-level `config.toml` key that controls Codex's built-in web-search tool.
pub(crate) const CODEX_WEB_SEARCH_FIELD: &str = "web_search";
/// Managed value for providers that disable hosted search.
pub(crate) const CODEX_WEB_SEARCH_DISABLED: &str = "disabled";
/// 已确认原生 `/responses` 网关不接受 OpenAI hosted web_search 的主机片段。
pub const CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID: &str = "cc-switch-official";
const CODEX_WEB_SEARCH_REJECT_HOSTS: &[&str] = &[
    "bigmodel.cn",
    "z.ai",
    "xiaomimimo.com",
    "longcat.chat",
    "minimax.io",
    "minimaxi.com",
];
/// 已确认原生 `/responses` 网关不接受 OpenAI hosted web_search 的模型品牌前缀。
const CODEX_WEB_SEARCH_REJECT_MODEL_PREFIXES: &[&str] =
    &["mimo", "longcat", "minimax", "qwen3-coder"];
const CODEX_MODEL_CATALOG_TEMPLATE_SLUG: &str = "gpt-5.5";
const CODEX_OPENAI_MODEL_PROVIDER_ID: &str = "openai";
const CODEX_PROXY_AUTH_PLACEHOLDER: &str = "PROXY_MANAGED";
const CODEX_CUSTOM_HISTORY_ALIAS_HEADER: &str = "x-cc-switch-history-provider-alias";
const CC_SWITCH_MANAGED_AGENT_MARKER: &str =
    "# Managed by CCSwitchMulti. Do not edit this file by hand.";
const CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN: &str = "[CCSWITCHMULTI_SUBAGENT_V2_POLICY_BEGIN]";
const CC_SWITCH_SUBAGENT_V2_POLICY_END: &str = "[CCSWITCHMULTI_SUBAGENT_V2_POLICY_END]";
const CC_SWITCH_CODEX_AGENT_THREADS: i64 = 6;
const CC_SWITCH_CODEX_AGENT_DEPTH: i64 = 1;
const DEEPSEEK_WINDOWS_EXECUTION_GUIDANCE: &str = "On Windows, use PowerShell syntax and minimal directed commands. For content, use `rg <pattern> <named-path>`; for file discovery, use `rg --files <named-path>`. Use narrow `-g` includes and excludes, including `-g '!node_modules/**'`, `-g '!.git/**'`, `-g '!target/**'`, `-g '!dist/**'`, and `-g '!generated/**'`. First identify a narrow source or test subtree; never recursively scan a user profile/home, drive root, or broad repository root.\nDo not use Unix-only commands such as `wc`, and do not assume `Select-String -Recurse` exists; if `rg` is unavailable, only after identifying a narrow target use `Get-ChildItem -LiteralPath <narrow-target> -File -Recurse | Select-String`.\nFor ordinary read-only inspection, call tools without escalation metadata or a justification.\nStop and report as soon as the requested evidence is sufficient; do not keep scanning merely to be exhaustive.";

/// Codex model catalog 的工具配置画像。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexCatalogToolProfile {
    /// 走本地代理的 Chat/Responses 转换路径，保留 GPT 模板里的工具能力。
    ProxyChat,
    /// 直连原生 `/responses` 网关，避免 Codex 发出部分国产网关不接受的 hosted/freeform 工具。
    NativeResponses,
    /// Codex talks (through cc-switch's proxy) to a native Anthropic Messages
    /// gateway. Like `NativeResponses` it must suppress Codex's freeform custom
    /// tools — the Responses→Anthropic transform keeps only `function` tools.
    /// Additionally the Codex `web_search` hosted tool is unusable on this path
    /// (the transform drops it), so it is always disabled — see
    /// `prepare_codex_config_text_with_model_catalog_impl`.
    Anthropic,
}

impl CodexCatalogToolProfile {
    /// 从 provider `apiFormat` 解析 catalog 画像。
    pub fn from_api_format(api_format: Option<&str>) -> Self {
        match api_format {
            Some("anthropic") => Self::Anthropic,
            Some("openai_responses") => Self::NativeResponses,
            _ => Self::ProxyChat,
        }
    }
}

/// Reserved built-in provider IDs from OpenAI Codex's config/model-provider
/// catalog. The match is case-sensitive, just like Codex's provider map.
/// `oss` and `ollama-chat` are legacy aliases, not reserved table IDs.
const CODEX_RESERVED_MODEL_PROVIDER_IDS: &[&str] = &[
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    CODEX_GCP_MODEL_PROVIDER_ID,
    "openai",
    "ollama",
    "lmstudio",
];
const CODEX_GCP_MODEL_PROVIDER_ID: &str = "gcp";

/// 获取 Codex 配置目录路径
pub fn get_codex_config_dir() -> PathBuf {
    if let Some(custom) = crate::settings::get_codex_override_dir() {
        return custom;
    }

    get_home_dir().join(".codex")
}

/// 获取 Codex auth.json 路径
pub fn get_codex_auth_path() -> PathBuf {
    get_codex_config_dir().join("auth.json")
}

/// 获取 Codex config.toml 路径
pub fn get_codex_config_path() -> PathBuf {
    get_codex_config_dir().join("config.toml")
}

pub fn get_codex_model_catalog_path() -> PathBuf {
    get_codex_config_dir().join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
}

/// 读取 Codex `config.toml` 顶层模型名。
fn codex_top_level_model(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<toml::Value>().ok()?;
    doc.get("model")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// Parse the host from either an absolute URL or a bare host and normalize it
/// for vendor-boundary checks. Invalid or hostless values are not classified.
pub(crate) fn codex_url_host(url_or_host: &str) -> Option<String> {
    let trimmed = url_or_host.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed)
        .or_else(|_| url::Url::parse(&format!("https://{trimmed}")))
        .ok()?;
    parsed
        .host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
}

/// Match a host exactly or below a vendor domain. Paths and lookalike suffixes
/// such as `z.ai.example.com` or `xyz.ai` never satisfy the boundary.
pub(crate) fn codex_url_host_matches_any(url_or_host: &str, hosts: &[&str]) -> bool {
    let Some(host) = codex_url_host(url_or_host) else {
        return false;
    };
    hosts.iter().any(|candidate| {
        let candidate = candidate.trim_start_matches('.').to_ascii_lowercase();
        host == candidate || host.ends_with(&format!(".{candidate}"))
    })
}

/// 判断原生 `/responses` 网关是否应禁用 Codex hosted web_search。
fn codex_native_gateway_rejects_web_search(config_text: &str) -> bool {
    if let Some(base_url) = extract_codex_base_url(config_text) {
        if codex_url_host_matches_any(&base_url, CODEX_WEB_SEARCH_REJECT_HOSTS) {
            return true;
        }
    }

    if let Some(model) = codex_top_level_model(config_text) {
        let model = model.to_ascii_lowercase();
        let model = model.rsplit('/').next().unwrap_or(model.as_str());
        if CODEX_WEB_SEARCH_REJECT_MODEL_PREFIXES
            .iter()
            .any(|prefix| model.starts_with(prefix))
        {
            return true;
        }
    }

    false
}

/// 获取 Codex 官方自定义 Agent 目录路径。
pub fn get_codex_agents_dir() -> PathBuf {
    get_codex_config_dir().join("agents")
}

/// 获取 Codex 供应商配置文件路径
#[allow(dead_code)]
pub fn get_codex_provider_paths(
    provider_id: &str,
    provider_name: Option<&str>,
) -> (PathBuf, PathBuf) {
    let base_name = provider_name
        .map(sanitize_provider_name)
        .unwrap_or_else(|| sanitize_provider_name(provider_id));

    let auth_path = get_codex_config_dir().join(format!("auth-{base_name}.json"));
    let config_path = get_codex_config_dir().join(format!("config-{base_name}.toml"));

    (auth_path, config_path)
}

/// 删除 Codex 供应商配置文件
#[allow(dead_code)]
pub fn delete_codex_provider_config(
    provider_id: &str,
    provider_name: &str,
) -> Result<(), AppError> {
    let (auth_path, config_path) = get_codex_provider_paths(provider_id, Some(provider_name));

    delete_file(&auth_path).ok();
    delete_file(&config_path).ok();

    Ok(())
}

/// 原子写 Codex 的 `auth.json` 与 `config.toml`，在第二步失败时回滚第一步
// Low-level snapshot writer. Unlike a managed provider publication, restoring
// a snapshot must not migrate away settings from the original configuration.
pub fn write_codex_live_atomic(
    auth: &Value,
    config_text_opt: Option<&str>,
) -> Result<(), AppError> {
    let _guard = codex_live_write_lock()
        .lock()
        .map_err(|_| AppError::Config("Codex live config write lock is poisoned".to_string()))?;
    write_codex_live_atomic_locked(auth, config_text_opt)
}

fn write_codex_live_atomic_locked(
    auth: &Value,
    config_text_opt: Option<&str>,
) -> Result<(), AppError> {
    let config_path = get_codex_config_path();
    let cfg_text = match config_text_opt {
        Some(s) => with_codex_env_injection(&normalize_codex_config_text_for_live_read(s)?),
        None => String::new(),
    };
    if !cfg_text.trim().is_empty() {
        toml::from_str::<toml::Table>(&cfg_text).map_err(|e| AppError::toml(&config_path, e))?;
    }
    write_codex_auth_and_config_locked(auth, &config_path, &cfg_text)?;
    record_codex_managed_config_write(&cfg_text);
    Ok(())
}

fn write_codex_auth_and_config_locked(
    auth: &Value,
    config_path: &Path,
    config_text: &str,
) -> Result<Vec<u8>, AppError> {
    let auth_path = get_codex_auth_path();
    let old_auth = capture_optional_file(&auth_path)?;
    let written_auth = crate::config::write_json_file_with_contents(&auth_path, auth)?;
    if let Err(error) = write_text_file(config_path, config_text) {
        if capture_optional_file(&auth_path)?.as_deref() == Some(written_auth.as_slice()) {
            restore_optional_file(&auth_path, old_auth.as_deref())?;
        }
        return Err(error);
    }
    Ok(written_auth)
}

/// 读取 `~/.codex/config.toml`，若不存在返回空字符串
pub fn read_codex_config_text() -> Result<String, AppError> {
    let path = get_codex_config_path();
    if path.exists() {
        std::fs::read_to_string(&path).map_err(|e| AppError::io(&path, e))
    } else {
        Ok(String::new())
    }
}

/// Unlike the optional reader, a missing live snapshot is unavailable, not an
/// intentional empty configuration that relinquishes catalog ownership.
pub(crate) fn read_existing_codex_config_text() -> Result<String, AppError> {
    read_existing_codex_config_text_at(&get_codex_config_path())
}

fn read_existing_codex_config_text_at(path: &Path) -> Result<String, AppError> {
    std::fs::read_to_string(path).map_err(|error| AppError::io(path, error))
}

/// 对非空的 TOML 文本进行语法校验
pub fn validate_config_toml(text: &str) -> Result<(), AppError> {
    if text.trim().is_empty() {
        return Ok(());
    }
    toml::from_str::<toml::Table>(text)
        .map(|_| ())
        .map_err(|e| AppError::toml(Path::new("config.toml"), e))
}

fn line_toggles_toml_multiline_string(line: &str, delimiter: &str) -> bool {
    let mut count = 0usize;
    let mut offset = 0usize;
    while let Some(relative) = line[offset..].find(delimiter) {
        let index = offset + relative;
        if delimiter == "'''"
            || index == 0
            || line.as_bytes().get(index.wrapping_sub(1)) != Some(&b'\\')
        {
            count += 1;
        }
        offset = index + delimiter.len();
    }
    count % 2 == 1
}

fn escape_unescaped_toml_windows_path(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }

    let mut output = String::with_capacity(value.len() + 8);
    let mut chars = value.chars().peekable();
    let mut repaired = false;
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }

        let mut run = 1usize;
        while chars.peek() == Some(&'\\') {
            chars.next();
            run += 1;
        }
        if run % 2 == 1 {
            repaired = true;
        }
        for _ in 0..run.div_ceil(2) {
            output.push_str("\\\\");
        }
    }

    repaired.then_some(output)
}

fn repair_root_notify_windows_path_line(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let notify_tail = trimmed.strip_prefix("notify")?;
    if !notify_tail.trim_start().starts_with('=') {
        return None;
    }
    let array_start = line.find('[')?;
    let array_tail = &line[array_start + 1..];
    let quote_offset = match (array_tail.find('"'), array_tail.find('\'')) {
        (Some(basic), Some(literal)) => basic.min(literal),
        (Some(basic), None) => basic,
        (None, Some(literal)) => literal,
        (None, None) => return None,
    };
    let quote_start = quote_offset + array_start + 1;
    let quote = line.as_bytes()[quote_start] as char;
    let value_start = quote_start + 1;
    let quote_end = line[value_start..].find(quote)? + value_start;
    let value = &line[value_start..quote_end];
    let escaped = escape_unescaped_toml_windows_path(value)?;

    let mut output = String::with_capacity(line.len() + escaped.len() - value.len());
    output.push_str(&line[..value_start]);
    output.push_str(&escaped);
    output.push_str(&line[quote_end..]);
    Some(output)
}

fn repair_projects_windows_path_table_line(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let prefix = "[projects.\"";
    let path_start_in_trimmed = prefix.len();
    if !trimmed.starts_with(prefix) {
        return None;
    }

    let suffix_start_in_trimmed =
        trimmed[path_start_in_trimmed..].find("\"]")? + path_start_in_trimmed;
    let path = &trimmed[path_start_in_trimmed..suffix_start_in_trimmed];
    if !looks_like_windows_path(path) {
        return None;
    }
    let escaped = escape_unescaped_toml_windows_path(path)?;
    let indentation_len = line.len() - trimmed.len();
    let path_start = indentation_len + path_start_in_trimmed;
    let path_end = indentation_len + suffix_start_in_trimmed;

    let mut output = String::with_capacity(line.len() + escaped.len() - path.len());
    output.push_str(&line[..path_start]);
    output.push_str(&escaped);
    output.push_str(&line[path_end..]);
    Some(output)
}

fn looks_like_windows_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

/// Codex Desktop 的 Windows Computer Use 初始化器曾生成过裸反斜杠的根级
/// `notify = ["C:\Users\...", ...]`。在 TOML basic string 中 `\U` 会被解释为
/// 8 位 Unicode 转义并使整个 Live 配置不可解析。这里只在原文本确实无效时，
/// 对首个 table 之前、且不在多行字符串内的根级 notify 命令路径做规范化；用户
/// 的其他 TOML、说明文字和已经合法的双反斜杠保持逐字不变。
fn normalize_codex_config_text_for_live_read(text: &str) -> Result<String, AppError> {
    if validate_config_toml(text).is_ok() {
        return Ok(text.to_string());
    }

    let mut output = String::with_capacity(text.len() + 16);
    let mut in_basic_multiline = false;
    let mut in_literal_multiline = false;
    let mut root_scope = true;
    let mut repaired = false;

    for line in text.split_inclusive('\n') {
        let outside_multiline = !in_basic_multiline && !in_literal_multiline;
        if outside_multiline && root_scope && line.trim_start().starts_with('[') {
            root_scope = false;
        }

        if outside_multiline {
            if let Some(next) = repair_projects_windows_path_table_line(line) {
                output.push_str(&next);
                repaired = true;
            } else if root_scope {
                if let Some(next) = repair_root_notify_windows_path_line(line) {
                    output.push_str(&next);
                    repaired = true;
                } else {
                    output.push_str(line);
                }
            } else {
                output.push_str(line);
            }
        } else if in_basic_multiline {
            if let Some(next) = repair_root_notify_windows_path_line(line) {
                output.push_str(&next);
                repaired = true;
            } else {
                output.push_str(line);
            }
        } else {
            output.push_str(line);
        }

        if !in_literal_multiline && line_toggles_toml_multiline_string(line, "\"\"\"") {
            in_basic_multiline = !in_basic_multiline;
        }
        if !in_basic_multiline && line_toggles_toml_multiline_string(line, "'''") {
            in_literal_multiline = !in_literal_multiline;
        }
    }

    if repaired {
        validate_config_toml(&output)?;
        log::warn!("Normalized an invalid unescaped Windows path in Codex Live configuration");
        return Ok(output);
    }

    validate_config_toml(text)?;
    Ok(text.to_string())
}

/// 读取并校验 `~/.codex/config.toml`，返回文本（可能为空）
pub fn read_and_validate_codex_config_text() -> Result<String, AppError> {
    let s = read_codex_config_text()?;
    normalize_codex_config_text_for_live_read(&s)
}

fn active_codex_model_provider_id(doc: &DocumentMut) -> Option<String> {
    doc.get("model_provider")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn record_codex_managed_config_write(config_text: &str) {
    if let Err(error) = crate::codex_config_consistency::record_managed_config_write(config_text) {
        log::warn!("Codex managed-config activation receipt could not be updated: {error}");
    }
}

pub(crate) fn is_custom_codex_model_provider_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && !CODEX_RESERVED_MODEL_PROVIDER_IDS.contains(&id)
}

/// Write only Codex `config.toml` for provider switching.
///
/// Codex login state lives in `auth.json`; provider routing, endpoint, model,
/// and provider-scoped bearer tokens live in `config.toml`. Provider switches
/// should not overwrite the user's ChatGPT login cache.
pub fn write_codex_live_config_atomic(config_text_opt: Option<&str>) -> Result<(), AppError> {
    let _guard = codex_live_write_lock()
        .lock()
        .map_err(|_| AppError::Config("Codex live config write lock is poisoned".to_string()))?;
    write_codex_live_config_atomic_locked(config_text_opt)
}

fn codex_live_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Reapply only environment entries whose ownership is already recorded by
/// CCSwitchMulti. Failure is non-fatal for provider switching: the structured
/// environment-injection status keeps the error visible and offers retry,
/// while routing writes remain available.
fn with_codex_env_injection(config_text: &str) -> String {
    if config_text.trim().is_empty() {
        return config_text.to_string();
    }
    match crate::env_injection::inject_owned_into_codex_live(config_text) {
        Ok(text) => text,
        Err(error) => {
            log::warn!("Codex environment injection could not be reapplied: {error}");
            config_text.to_string()
        }
    }
}

/// Keep fork-owned settings and imported snapshots intact. Only native live
/// publications drop the retired root key. Codex's local `[history]` policy
/// is independent of Responses storage and must not be changed here.
pub(crate) fn filter_retired_codex_live_settings(
    mut config_text: String,
) -> Result<String, AppError> {
    let document = toml_edit::ImDocument::parse(config_text.as_str()).map_err(|_| {
        AppError::Config("Invalid Codex config.toml during managed publication".to_string())
    })?;
    let Some((key, item)) = document
        .as_table()
        .get_key_value(RETIRED_CODEX_RESPONSE_STORAGE_KEY)
    else {
        return Ok(config_text);
    };
    if let (Some(key_span), Some(value_span)) = (key.span(), item.as_value().and_then(|v| v.span()))
    {
        // The parser identified a root assignment (including quoted/escaped
        // keys). Drop that assignment's lines without changing adjacent
        // comments, catalog revision markers or the user's line endings.
        let start = config_text[..key_span.start]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let end = config_text[value_span.end..]
            .find('\n')
            .map_or(config_text.len(), |i| value_span.end + i + 1);
        config_text.replace_range(start..end, "");
        return Ok(config_text);
    }
    // Also exclude a root table accidentally stored under the retired name.
    let mut document = document.into_mut();
    document
        .as_table_mut()
        .remove(RETIRED_CODEX_RESPONSE_STORAGE_KEY);
    Ok(document.to_string())
}

/// Reattach fork-owned data that cannot be recovered from a native projection.
/// An older native file may still carry this key with a different value, but
/// only the saved provider or Common Config owns the already persisted value.
pub(crate) fn restore_retired_codex_settings_for_backfill(
    observed: &str,
    saved: &str,
) -> Result<Option<String>, AppError> {
    restore_saved_codex_config_fields(observed, saved, &[&[RETIRED_CODEX_RESPONSE_STORAGE_KEY]])
}

fn restore_saved_codex_config_fields(
    observed: &str,
    saved: &str,
    groups: &[&[&str]],
) -> Result<Option<String>, AppError> {
    let saved = saved.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Invalid saved Codex TOML during config backfill".to_string())
    })?;
    let mut fields = groups
        .iter()
        .filter(|group| group.iter().any(|field| saved.get(field).is_some()))
        .flat_map(|group| group.iter().copied())
        .peekable();
    if fields.peek().is_none() {
        return Ok(None);
    }
    let mut document = observed.parse::<DocumentMut>().map_err(|_| {
        AppError::Config("Invalid observed Codex TOML during config backfill".to_string())
    })?;
    for field in fields {
        if let Some((key, item)) = saved.as_table().get_key_value(field) {
            document.as_table_mut().insert_formatted(key, item.clone());
        } else {
            document.as_table_mut().remove(field);
        }
    }
    Ok(Some(document.to_string()))
}

fn write_codex_live_config_atomic_locked(config_text_opt: Option<&str>) -> Result<(), AppError> {
    let config_path = get_codex_config_path();
    let cfg_text = match config_text_opt {
        Some(config_text) => {
            with_codex_env_injection(&normalize_codex_config_text_for_live_read(config_text)?)
        }
        None => String::new(),
    };

    let cfg_text = filter_retired_codex_live_settings(cfg_text)?;
    write_text_file(&config_path, &cfg_text)?;
    record_codex_managed_config_write(&cfg_text);
    Ok(())
}

#[cfg(test)]
type TestCodexReconcileMutations = HashMap<PathBuf, std::collections::VecDeque<Vec<u8>>>;

#[cfg(test)]
fn test_codex_reconcile_mutations() -> &'static Mutex<TestCodexReconcileMutations> {
    static MUTATIONS: OnceLock<Mutex<TestCodexReconcileMutations>> = OnceLock::new();
    MUTATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn set_test_codex_reconcile_mutations(mutations: Vec<Vec<u8>>) {
    let path = get_codex_config_path();
    let mut pending = test_codex_reconcile_mutations()
        .lock()
        .expect("Codex reconcile mutation lock");
    if mutations.is_empty() {
        pending.remove(&path);
    } else {
        pending.insert(path, mutations.into());
    }
}

#[cfg(test)]
thread_local! {
    static TEST_CODEX_RECONCILE_OBSERVER: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_codex_reconcile_observer(observer: impl FnOnce() + 'static) {
    TEST_CODEX_RECONCILE_OBSERVER.set(Some(Box::new(observer)));
}

#[cfg(test)]
fn apply_test_codex_reconcile_mutation(path: &Path) -> Result<(), AppError> {
    if let Some(observer) = TEST_CODEX_RECONCILE_OBSERVER.take() {
        observer();
    }
    let mutation = {
        let mut mutations = test_codex_reconcile_mutations()
            .lock()
            .expect("Codex reconcile mutation lock");
        if let Some(queue) = mutations.get_mut(path) {
            let mutation = queue.pop_front();
            if queue.is_empty() {
                mutations.remove(path);
            }
            mutation
        } else {
            None
        }
    };
    if let Some(bytes) = mutation {
        fs::write(path, bytes).map_err(|error| AppError::io(path, error))?;
    }
    Ok(())
}

/// Rebuild and atomically replace Codex `config.toml` from an exact current
/// byte snapshot. All CCSM writers share the same in-process lock. External
/// changes observed before replacement or after our replacement cause a
/// bounded rebuild from the latest snapshot instead of a stale overwrite.
pub(crate) fn reconcile_codex_live_config_atomic<F>(build: F) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<String, AppError>,
{
    reconcile_codex_live_with_auth_atomic(None, build)
}

/// Restore an earlier snapshot only if the live config is still our write.
/// Unlike a managed update, rollback preserves legacy settings in that snapshot.
pub(crate) fn rollback_codex_live_config(written: &str, snapshot: &str) -> Result<(), AppError> {
    reconcile_codex_live_config_atomic_impl(
        None,
        CodexLiveConfigWrite::SnapshotRestore,
        |live| {
            if live != written {
                return Err(AppError::Config(
                    "Codex rollback refused because config.toml changed concurrently".to_string(),
                ));
            }
            Ok(Some((snapshot.to_string(), ())))
        },
        |_, (), commit| commit(),
    )
    .map(|_| ())
}

/// Reconcile only if the current live config still qualifies for the change.
pub(crate) fn reconcile_codex_live_config_if<F>(mut build: F) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<Option<String>, AppError>,
{
    reconcile_codex_live_config_atomic_impl(
        None,
        CodexLiveConfigWrite::Managed,
        |before| build(before).map(|config| config.map(|text| (text, ()))),
        |_, (), commit| commit(),
    )
}

pub(crate) fn reconcile_codex_live_with_auth_atomic<F>(
    auth: Option<&Value>,
    mut build: F,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<String, AppError>,
{
    reconcile_codex_live_config_atomic_impl(
        auth,
        CodexLiveConfigWrite::Managed,
        |before| build(before).map(|config| Some((config, ()))),
        |_, (), commit| commit(),
    )
}

pub(crate) type CommitCodexLiveConfig<'a> = dyn FnMut() -> Result<bool, AppError> + 'a;

pub(crate) fn reconcile_codex_live_config_with_publication<F, P>(
    mut build: F,
    publish: P,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<String, AppError>,
    P: FnMut(&str, &mut CommitCodexLiveConfig<'_>) -> Result<bool, AppError>,
{
    let mut publish = publish;
    reconcile_codex_live_config_atomic_impl(
        None,
        CodexLiveConfigWrite::Managed,
        |before| build(before).map(|config| Some((config, ()))),
        |before, (), commit| publish(before, commit),
    )
}

pub(crate) fn reconcile_codex_live_config_with_staged_publication<T, F, P>(
    mut build: F,
    mut publish: P,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<(String, T), AppError>,
    P: FnMut(T, &mut CommitCodexLiveConfig<'_>) -> Result<bool, AppError>,
{
    reconcile_codex_live_config_atomic_impl(
        None,
        CodexLiveConfigWrite::Managed,
        |before| build(before).map(Some),
        |_, publication, commit| publish(publication, commit),
    )
}

enum CodexLiveConfigWrite {
    Managed,
    SnapshotRestore,
}

fn reconcile_codex_live_config_atomic_impl<T, F, P>(
    auth: Option<&Value>,
    write: CodexLiveConfigWrite,
    mut build: F,
    mut publish_and_commit: P,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<Option<(String, T)>, AppError>,
    P: FnMut(&str, T, &mut CommitCodexLiveConfig<'_>) -> Result<bool, AppError>,
{
    let _guard = codex_live_write_lock()
        .lock()
        .map_err(|_| AppError::Config("Codex live config write lock is poisoned".to_string()))?;
    const MAX_ATTEMPTS: usize = 4;
    let config_path = get_codex_config_path();
    let initial_auth = auth
        .map(|_| capture_optional_file(&get_codex_auth_path()))
        .transpose()?;
    let mut written_auth = None;

    let result = (|| {
        for attempt in 1..=MAX_ATTEMPTS {
            let before = capture_optional_file(&config_path)?;
            let before_text =
                std::str::from_utf8(before.as_deref().unwrap_or_default()).map_err(|error| {
                    AppError::Config(format!("Codex config.toml is not valid UTF-8: {error}"))
                })?;
            let build_input = match write {
                CodexLiveConfigWrite::Managed => {
                    std::borrow::Cow::Owned(normalize_codex_config_text_for_live_read(before_text)?)
                }
                CodexLiveConfigWrite::SnapshotRestore => std::borrow::Cow::Borrowed(before_text),
            };
            let Some((config, publication)) = build(&build_input)? else {
                return Ok(before_text.to_owned());
            };
            let candidate = match write {
                CodexLiveConfigWrite::Managed => {
                    let built = with_codex_env_injection(&config);
                    filter_retired_codex_live_settings(normalize_codex_config_text_for_live_read(
                        &built,
                    )?)?
                }
                CodexLiveConfigWrite::SnapshotRestore => {
                    validate_config_toml(&config)?;
                    config
                }
            };

            #[cfg(test)]
            apply_test_codex_reconcile_mutation(&config_path)?;

            let observed = capture_optional_file(&config_path)?;
            if observed != before {
                log::warn!(
                "Codex config.toml changed during reconcile attempt {attempt}/{MAX_ATTEMPTS}; rebuilding from the latest snapshot"
            );
                continue;
            }
            // Verify both sides of the write while publication can still roll back.
            let mut wrote_config = false;
            let mut commit = || {
                if capture_optional_file(&config_path)? != before {
                    return Ok(false);
                }
                if let Some(auth) = auth {
                    written_auth = Some(write_codex_auth_and_config_locked(
                        auth,
                        &config_path,
                        &candidate,
                    )?);
                } else {
                    atomic_write(&config_path, candidate.as_bytes())?;
                }
                wrote_config = true;
                if capture_optional_file(&config_path)?.as_deref() == Some(candidate.as_bytes()) {
                    return Ok(true);
                }
                log::warn!(
                "Codex config.toml changed after reconcile attempt {attempt}/{MAX_ATTEMPTS}; rebuilding from the latest snapshot"
            );
                Ok(false)
            };
            match publish_and_commit(before_text, publication, &mut commit) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    // SQLite can reject its transaction after the Live write was verified.
                    // Restore only our write and preserve any newer external edit.
                    if wrote_config {
                        let restore = capture_optional_file(&config_path).and_then(|current| {
                            if current.as_deref() == Some(candidate.as_bytes()) {
                                restore_optional_file(&config_path, before.as_deref())?;
                            }
                            Ok(())
                        });
                        if let Err(restore_error) = restore {
                            return Err(AppError::Config(format!(
                                "{error}. Failed to restore Codex config.toml: {restore_error}"
                            )));
                        }
                    }
                    return Err(error);
                }
            }
            record_codex_managed_config_write(&candidate);
            return Ok(candidate);
        }

        Err(AppError::Config(
            "codex_live_config_concurrent_modification: config.toml kept changing while CCSwitchMulti was reconciling it"
                .to_string(),
        ))
    })();
    if result.is_err() {
        if let Some(written_auth) = written_auth {
            let auth_path = get_codex_auth_path();
            if capture_optional_file(&auth_path)?.as_deref() == Some(written_auth.as_slice()) {
                restore_optional_file(&auth_path, initial_auth.flatten().as_deref())?;
            }
        }
    }
    result
}

pub fn extract_codex_auth_api_key(auth: &Value) -> Option<String> {
    auth.get("OPENAI_API_KEY")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

pub fn extract_codex_api_key(auth: Option<&Value>, config_text: Option<&str>) -> Option<String> {
    auth.and_then(extract_codex_auth_api_key)
        .or_else(|| config_text.and_then(extract_codex_experimental_bearer_token))
}

/// Extract the upstream base URL from a Codex `config.toml` string.
///
/// Prefers the active `[model_providers.<model_provider>].base_url`, falling
/// back to a top-level `base_url`. Deliberately never reads a non-active
/// `[model_providers.*]` section — the frontend `extractCodexBaseUrl`
/// (`getRecoverableBaseUrlAssignments`) excludes those too, and a leftover
/// section unrelated to the active provider must not leak into `{{baseUrl}}`.
pub fn extract_codex_base_url(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<toml::Value>().ok()?;

    let active_provider = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty());

    if active_provider.is_none_or(|provider| provider == CODEX_OPENAI_MODEL_PROVIDER_ID) {
        if let Some(base_url) = doc.get("openai_base_url").and_then(|v| v.as_str()) {
            return Some(base_url.to_string());
        }
    }

    if let Some(active_provider) = active_provider {
        if let Some(base_url) = doc
            .get("model_providers")
            .and_then(|providers| providers.get(active_provider))
            .and_then(|provider| provider.get("base_url"))
            .and_then(|v| v.as_str())
        {
            return Some(base_url.to_string());
        }
    }

    doc.get("base_url")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

pub fn codex_auth_has_login_material(auth: &Value) -> bool {
    let Some(obj) = auth.as_object() else {
        return false;
    };

    obj.iter().any(|(key, value)| {
        if key == "auth_mode" {
            return false;
        }

        if key == "OPENAI_API_KEY" {
            return value
                .as_str()
                .map(str::trim)
                .is_some_and(|token| !token.is_empty());
        }

        match value {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            _ => true,
        }
    })
}

pub fn codex_auth_has_oauth_login_material(auth: &Value) -> bool {
    let Some(obj) = auth.as_object() else {
        return false;
    };

    obj.iter().any(|(key, value)| {
        if key == "auth_mode" || key == "OPENAI_API_KEY" {
            return false;
        }

        match value {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            _ => true,
        }
    })
}

/// 读取 Codex OAuth auth.json 里的账号 id，用于区分同账号保留和跨账号切换。
pub(crate) fn codex_oauth_account_id(auth: &Value) -> Option<&str> {
    auth.pointer("/tokens/account_id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 读取当前 Codex Desktop auth.json 的 ChatGPT account id。
pub(crate) fn get_live_codex_oauth_account_id() -> Option<String> {
    let auth: Value = read_json_file(&get_codex_auth_path()).ok()?;
    codex_oauth_account_id(&auth).map(ToString::to_string)
}

/// 判断 official provider 切换时是否应该保留当前 live OAuth 登录态。
///
/// 同一个账号的 DB 快照可能是旧 token，此时应保留 live auth；如果能确认目标
/// provider 是另一个 OAuth 账号，则必须写入目标 auth，支持用户在多个官方账号间切换。
fn should_preserve_live_codex_oauth_for_official_switch(target_auth: &Value) -> bool {
    let Ok(live_auth) = read_json_file(&get_codex_auth_path()) else {
        return false;
    };
    if !codex_auth_has_oauth_login_material(&live_auth) {
        return false;
    }

    match (
        codex_oauth_account_id(&live_auth),
        codex_oauth_account_id(target_auth),
    ) {
        (Some(live_account), Some(target_account)) => live_account == target_account,
        _ => codex_auth_has_oauth_login_material(target_auth),
    }
}

/// True only when the auth carries material Codex itself authenticates with
/// ahead of the API-key fallback: OAuth tokens or another first-class login
/// carrier. Unlike `codex_auth_has_oauth_login_material`, pure metadata such
/// as `last_refresh` or `tokens.account_id` does NOT count — metadata must not
/// shield a stale third-party `OPENAI_API_KEY` from post-switch cleanup.
pub fn codex_auth_has_credential_login_material(auth: &Value) -> bool {
    let Some(obj) = auth.as_object() else {
        return false;
    };

    let value_present = |value: &Value| match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    };

    if ["personal_access_token", "agent_identity", "bedrock_api_key"]
        .iter()
        .any(|key| obj.get(*key).is_some_and(value_present))
    {
        return true;
    }

    obj.get("tokens")
        .and_then(Value::as_object)
        .is_some_and(|tokens| {
            ["id_token", "access_token", "refresh_token"]
                .iter()
                .any(|key| tokens.get(*key).is_some_and(value_present))
        })
}

/// True when live `auth.json` is the shape a preserve-off third-party switch
/// leaves behind: an `OPENAI_API_KEY` (possibly alongside metadata like
/// `auth_mode` / `last_refresh`) with no real login credential next to it.
pub fn codex_live_auth_is_stale_third_party_residue(live_auth: &Value) -> bool {
    if codex_auth_has_credential_login_material(live_auth) {
        return false;
    }
    live_auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|key| !key.is_empty())
}

/// After a normal switch to an official provider that carries no login
/// material of its own, delete a live `auth.json` that only holds a stale
/// third-party API key, so Codex shows its login screen instead of sending
/// the wrong key to the official endpoint (401 with no way to re-login).
///
/// Deleting the file — not writing `{}` — is deliberate: Codex resolves an
/// empty object to ChatGPT mode without tokens and errors at bootstrap,
/// while a missing file yields NotAuthenticated and the login screen,
/// matching Codex's own logout.
///
/// Callers must only invoke this after the outgoing provider was
/// successfully backfilled into the DB — that backfill holds the only other
/// copy of the third-party key. The switch backfill intentionally lacks the
/// proxy-side "no credentials in the builtin official row" guard
/// (`services/proxy.rs` `sync_live_config_to_provider`): that asymmetry is
/// what heals official API-key logins into the DB row, and this cleanup's
/// safety depends on it — do not align the two guards.
///
/// Returns Ok(true) when the file was deleted.
pub fn clear_stale_codex_live_auth_after_official_switch(
    db_auth: &Value,
) -> Result<bool, AppError> {
    if codex_auth_has_login_material(db_auth) {
        // A material-carrying official provider gets a full auth write;
        // nothing stale can remain.
        return Ok(false);
    }
    let auth_path = get_codex_auth_path();
    if !auth_path.exists() {
        return Ok(false);
    }
    let live_auth: Value = read_json_file(&auth_path)?;
    if !codex_live_auth_is_stale_third_party_residue(&live_auth) {
        return Ok(false);
    }
    delete_file(&auth_path)?;
    Ok(true)
}

pub fn should_restore_codex_provider_token_for_backfill(
    category: Option<&str>,
    template_settings: &Value,
) -> bool {
    if category == Some("official") {
        return false;
    }

    let Some(auth) = template_settings.get("auth") else {
        return true;
    };

    let has_provider_api_key = extract_codex_auth_api_key(auth).is_some();
    let has_oauth_login = codex_auth_has_oauth_login_material(auth);
    !has_oauth_login || has_provider_api_key
}

// Only the test override-file reader and its assertions use this fixture helper.
// Production catalog defaults use the shared explicit context-field reader.
#[cfg(test)]
fn parse_codex_positive_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(n)) => n.as_u64().filter(|v| *v > 0),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok().filter(|v| *v > 0),
        _ => None,
    }
}

/// 从 Codex 官方 models_cache 中读取模型上下文窗口。
///
/// Codex 自身会从官方模型源刷新 `models_cache.json`。这里把它作为官方
/// GPT/Codex 模型上下文的动态来源，避免把 OpenAI 经常调整的数值固化在
/// CC Switch 代码或用户 DB 中。读取失败时静默回退到后续默认值。
fn codex_cached_model_context_windows() -> std::collections::HashMap<String, u64> {
    let Ok(cache) = read_json_file_if_exists(&get_codex_models_cache_path()) else {
        return codex_oauth_model_context_windows_from_safe_fallback();
    };
    let trusted_cache = if cache
        .as_ref()
        .is_none_or(codex_models_cache_is_cc_switch_owned)
    {
        read_json_file_if_exists(&get_codex_models_cache_backup_path())
            .ok()
            .flatten()
            .filter(|backup| !codex_models_cache_is_cc_switch_owned(backup))
    } else {
        cache
    };
    let mut windows = trusted_cache
        .as_ref()
        .map(codex_model_context_windows_from_cache)
        .unwrap_or_default();
    if windows.is_empty() {
        windows = codex_oauth_model_context_windows_from_safe_fallback();
    }
    if windows.is_empty() {
        windows = codex_model_context_windows_from_cache(&json!({
            "models": codex_official_models_cache().unwrap_or_default()
        }));
    }
    windows
}

fn codex_model_context_windows_from_cache(cache: &Value) -> std::collections::HashMap<String, u64> {
    let mut windows = std::collections::HashMap::new();

    if let Some(models) = cache.get("models").and_then(Value::as_array) {
        for model in models {
            let Some(id) = model
                .get("slug")
                .or_else(|| model.get("model"))
                .or_else(|| model.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if let Some(context_window) = crate::codex_context::explicit_context_window(
                model,
                &["context_window", "contextWindow"],
            ) {
                windows.insert(id.to_string(), context_window);
            }
        }
    }

    if let Some(models) = cache.get("models").and_then(Value::as_object) {
        for (fallback_id, model) in models {
            let id = model
                .get("slug")
                .or_else(|| model.get("model"))
                .or_else(|| model.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .unwrap_or(fallback_id);
            if let Some(context_window) = crate::codex_context::explicit_context_window(
                model,
                &["context_window", "contextWindow"],
            ) {
                windows.insert(id.to_string(), context_window);
            }
        }
    }

    windows
}

/// 当官方 models_cache 缺失时，返回不会触发 OAuth 刷新的安全上下文窗口兜底。
///
/// 配置生成和 provider 切换不是用户显式的在线模型查询，不能在这里创建独立
/// `CodexOAuthManager` 读取同一份 `codex_oauth_auth.json`。否则一旦 refresh token
/// 被官方轮换，app 托管的主 manager 仍可能持有旧 token，后续真实请求会误判为
/// OAuth 失效并清空账号。测试环境仍可通过覆盖文件注入窗口值，生产环境回退为空。
fn codex_oauth_model_context_windows_from_safe_fallback() -> std::collections::HashMap<String, u64>
{
    #[cfg(test)]
    if let Some(override_windows) = read_test_codex_oauth_context_window_override() {
        return override_windows;
    }

    std::collections::HashMap::new()
}

#[cfg(test)]
/// 读取测试专用的官方上下文窗口覆盖文件，避免真实网络请求污染单测。
fn read_test_codex_oauth_context_window_override() -> Option<std::collections::HashMap<String, u64>>
{
    let override_path = get_codex_config_dir().join("test-codex-oauth-context-windows.json");
    let Ok(Some(value)) = read_json_file_if_exists(&override_path) else {
        return None;
    };
    let Some(models) = value.as_object() else {
        return None;
    };

    Some(
        models
            .iter()
            .filter_map(|(model, context_window)| {
                parse_codex_positive_u64(Some(context_window)).map(|window| (model.clone(), window))
            })
            .collect(),
    )
}

fn extract_codex_top_level_u64(config_text: &str, field: &str) -> Option<u64> {
    let doc = config_text.parse::<toml::Value>().ok()?;
    doc.get(field)
        .and_then(|value| value.as_integer())
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
}

/// 读取 Codex config 顶层字符串字段，用于把当前默认模型投影到生成的 catalog。
fn extract_codex_top_level_string(config_text: &str, field: &str) -> Option<String> {
    let doc = config_text.parse::<toml::Value>().ok()?;
    doc.get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// 判断模型是否只能按文本模型写入 Codex catalog。
///
/// Spark 和已确认的 DeepSeek V4 文本模型兼容 Responses 文本工具调用，但 Codex 会根据
/// `input_modalities` 里的 `image` 自动注入 hosted `image_generation` 工具；
/// 这些模型不支持该工具，所以生成 catalog 时必须覆盖模板里的图片模态。
fn codex_catalog_model_name_is_text_only(model: &str) -> bool {
    let normalized = model
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();

    matches!(
        normalized.as_str(),
        "gpt53codexspark" | "deepseekv4flash" | "deepseekflash" | "deepseekv4pro" | "deepseekpro"
    )
}

/// 判断生成 catalog 时是否保留 OpenAI 官方 GPT 的速度/服务档。
///
/// 第三方和本地模型不应该继承 GPT 官方的 priority/fast 展示项，否则 UI 会暗示
/// 上游支持 Codex 官方服务档；但 OpenAI 官方 GPT 模型需要保留这些字段，避免
/// router catalog 吃掉 Codex 原生的速度选择。
fn codex_catalog_model_preserves_openai_service_tiers(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "gpt-5.5" | "gpt-5.4")
}

/// 从 `codexRouting.routes` 中读取指定模型的能力声明。
///
/// route 能力优先于历史模型名兜底；这样用户新增任意上游时，可以通过 UI 声明 text-only /
/// image capability，而不需要把模型名写死进后端。
fn codex_routing_capabilities_for_model<'a>(settings: &'a Value, model: &str) -> Option<&'a Value> {
    let routing = settings.get("codexRouting")?;
    if routing
        .get("enabled")
        .and_then(|value| value.as_bool())
        .is_some_and(|enabled| !enabled)
    {
        return None;
    }

    let routes = routing.get("routes").and_then(|value| value.as_array())?;
    routes
        .iter()
        .find(|route| codex_catalog_route_matches_model(route, model))
        .or_else(|| {
            routing
                .get("defaultRouteId")
                .or_else(|| routing.get("default_route_id"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|default_id| {
                    routes.iter().find(|route| {
                        route
                            .get("id")
                            .and_then(|value| value.as_str())
                            .is_some_and(|id| id.eq_ignore_ascii_case(default_id))
                    })
                })
        })
        .and_then(|route| route.get("capabilities"))
}

/// 判断 catalog 里的模型是否命中 route 的 model/prefix 匹配规则。
fn codex_catalog_route_matches_model(route: &Value, model: &str) -> bool {
    if route
        .get("enabled")
        .and_then(|value| value.as_bool())
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }

    let match_config = route.get("match").unwrap_or(route);
    if match_config
        .get("models")
        .or_else(|| route.get("models"))
        .or_else(|| route.pointer("/modelSelection/models"))
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(model))
    {
        return true;
    }

    let lower_model = model.to_ascii_lowercase();
    let prefix_match = match_config
        .get("prefixes")
        .or_else(|| match_config.get("matchPrefixes"))
        .or_else(|| match_config.get("match_prefixes"))
        .or_else(|| match_config.get("modelPrefixes"))
        .or_else(|| match_config.get("model_prefixes"))
        .or_else(|| route.get("matchPrefixes"))
        .or_else(|| route.get("match_prefixes"))
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty())
        .any(|prefix| lower_model.starts_with(&prefix.to_ascii_lowercase()));
    prefix_match && codex_catalog_route_include_allows(route, model)
}

fn codex_catalog_route_include_allows(route: &Value, model: &str) -> bool {
    let Some(models) = route
        .pointer("/modelSelection/models")
        .and_then(Value::as_array)
    else {
        return true;
    };
    models
        .iter()
        .filter_map(Value::as_str)
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(model))
}

/// 根据 route capability 判断 catalog 是否应写成 text-only。
/// 从 `modelCatalog.models[]` 中读取指定模型的能力声明。
///
/// route 能力仍是最强声明；catalog 能力用于 provider 预设和 MultiRouter 聚合目录，
/// 避免只靠模型名硬编码判断多模态能力。
fn codex_catalog_capabilities_for_model<'a>(settings: &'a Value, model: &str) -> Option<&'a Value> {
    let CatalogModelLookup::Found(entry) = lookup_catalog_model(settings, model) else {
        return None;
    };
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    Some(codex_catalog_model_capabilities(entry))
}

/// Read one reasoning level from either the official string form or the
/// object form used by newer Codex caches.
fn codex_reasoning_effort_name(level: &Value) -> Option<&str> {
    match level {
        Value::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then_some(value)
        }
        Value::Object(object) => ["effort", "reasoningEffort", "reasoning_effort"]
            .into_iter()
            .find_map(|field| {
                object
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            }),
        _ => None,
    }
}

fn codex_reasoning_level_description<'a>(level: &'a Value, effort: &'a str) -> &'a str {
    level
        .as_object()
        .and_then(|object| object.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .unwrap_or(effort)
}

const CODEX_PICKER_REASONING_LEVEL_FIELDS: [&str; 4] = [
    "supported_reasoning_levels",
    "supported_reasoning_efforts",
    "supportedReasoningEfforts",
    "supportedReasoningLevels",
];
const CODEX_PICKER_REASONING_ENTRY_FIELDS: [&str; 4] =
    ["effort", "reasoning_effort", "reasoningEffort", "effort"];
const CODEX_PICKER_DEFAULT_REASONING_FIELDS: [&str; 4] = [
    "default_reasoning_level",
    "default_reasoning_effort",
    "defaultReasoningEffort",
    "defaultReasoningLevel",
];

fn codex_picker_reasoning_levels(model: &serde_json::Map<String, Value>) -> Option<&[Value]> {
    // A declared empty array is as authoritative as a nonempty one.
    CODEX_PICKER_REASONING_LEVEL_FIELDS
        .iter()
        .find_map(|field| {
            model
                .get(*field)
                .and_then(Value::as_array)
                .map(Vec::as_slice)
        })
}

fn declared_codex_picker_default_reasoning_effort(
    model: &serde_json::Map<String, Value>,
) -> Option<&str> {
    CODEX_PICKER_DEFAULT_REASONING_FIELDS
        .iter()
        .find_map(|field| {
            model
                .get(*field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
        })
}

fn recognized_codex_picker_efforts(levels: &[Value]) -> impl Iterator<Item = &str> + Clone {
    levels.iter().filter_map(|level| {
        codex_reasoning_effort_name(level)
            .filter(|effort| effort.parse::<CodexReasoningEffort>().is_ok())
    })
}

fn codex_picker_default_reasoning_effort(model: &serde_json::Map<String, Value>) -> Option<&str> {
    let requested = declared_codex_picker_default_reasoning_effort(model)?;
    let Some(levels) = codex_picker_reasoning_levels(model) else {
        // Keep default-only legacy metadata on the wire without inventing levels.
        return Some(requested);
    };
    let mut efforts = recognized_codex_picker_efforts(levels);
    efforts
        .clone()
        .find(|effort| *effort == requested)
        .or_else(|| efforts.next())
}

fn write_codex_picker_default_reasoning_aliases(
    model: &mut serde_json::Map<String, Value>,
    default_effort: Option<&str>,
) {
    for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS {
        match default_effort {
            Some(effort) if field != "defaultReasoningLevel" || model.contains_key(field) => {
                model.insert(field.to_string(), json!(effort));
            }
            None => {
                model.remove(field);
            }
            _ => {}
        }
    }
}

fn project_codex_picker_reasoning_aliases(model: &mut serde_json::Map<String, Value>) {
    let default_effort = codex_picker_default_reasoning_effort(model).map(str::to_owned);
    write_codex_picker_default_reasoning_aliases(model, default_effort.as_deref());

    let Some(levels) = codex_picker_reasoning_levels(model).map(<[Value]>::to_vec) else {
        for field in CODEX_PICKER_REASONING_LEVEL_FIELDS {
            model.remove(field);
        }
        return;
    };

    for (field, entry_field) in CODEX_PICKER_REASONING_LEVEL_FIELDS
        .into_iter()
        .zip(CODEX_PICKER_REASONING_ENTRY_FIELDS)
    {
        match field {
            // Preserve extra metadata on native ModelInfo levels.
            "supported_reasoning_levels" if model.get(field).is_some_and(Value::is_array) => {
                continue;
            }
            "supported_reasoning_levels" | "supportedReasoningEfforts" => {}
            _ if model.contains_key(field) => {}
            _ => continue,
        }
        let projected = levels
            .iter()
            .filter_map(|level| {
                let effort = codex_reasoning_effort_name(level)?;
                let description = codex_reasoning_level_description(level, effort);
                Some(json!({ (entry_field): effort, "description": description }))
            })
            .collect();
        model.insert(field.to_string(), Value::Array(projected));
    }
}

/// 把 Provider 原生档位与已确认映射归一为 Codex 可选择的 reasoning levels。
fn apply_codex_model_reasoning_capability(
    entry_obj: &mut serde_json::Map<String, Value>,
    capability: Option<&crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability>,
) {
    for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS
        .into_iter()
        .chain(CODEX_PICKER_REASONING_LEVEL_FIELDS)
        .chain(["ccSwitchReasoningControl"])
    {
        entry_obj.remove(field);
    }
    entry_obj.insert(
        "supported_reasoning_levels".to_string(),
        Value::Array(Vec::new()),
    );
    let resolved =
        crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(capability);
    // Desktop's native picker only understands effort tokens. Retain the
    // canonical Boolean contract separately so its renderer can present an
    // on/off control without inventing Provider-native effort levels.
    if resolved.support_kind == ReasoningSupportKind::BooleanOnly {
        entry_obj.insert(
            "ccSwitchReasoningControl".to_string(),
            json!({
                "kind": "boolean",
                "disableAllowed": resolved.disable_allowed,
                "fingerprint": resolved.fingerprint
            }),
        );
    }
    if let Some(default_effort) = resolved.provider_default_effort {
        entry_obj.insert(
            "default_reasoning_level".to_string(),
            json!(default_effort.as_str()),
        );
    }
    entry_obj.insert(
        "supported_reasoning_levels".to_string(),
        Value::Array(
            resolved
                .codex_selectable_efforts
                .iter()
                .map(|effort| {
                    let effort = effort.as_str();
                    json!({ "effort": effort, "description": format!("{effort} effort") })
                })
                .collect(),
        ),
    );
}

/// 给 catalog 模型条目补齐 Codex Desktop app-server/renderer 使用的字段别名。
///
/// 这些字段不参与路由决策，只用于候选菜单、reasoning effort 和速度档展示。
/// 原始 `slug` / `display_name` / `supported_reasoning_levels` / `service_tiers`
/// 会保留，确保旧 Codex CLI 和官方 cc-switch 兼容路径不被破坏。
fn project_codex_desktop_model_fields(
    entry_obj: &mut serde_json::Map<String, Value>,
    spec: &CodexCatalogModelSpec,
) {
    entry_obj.insert("id".to_string(), json!(spec.model));
    entry_obj.insert("displayName".to_string(), json!(spec.display_name));
    entry_obj.insert("contextWindow".to_string(), json!(spec.context_window));
    entry_obj.insert("maxContextWindow".to_string(), json!(spec.context_window));
    project_codex_picker_reasoning_aliases(entry_obj);
    entry_obj.insert("visibility".to_string(), json!("list"));
    entry_obj.insert("show_in_picker".to_string(), json!(true));
    entry_obj.insert("supported_in_api".to_string(), json!(true));
    entry_obj.insert("hidden".to_string(), json!(false));
    entry_obj.insert("isDefault".to_string(), json!(spec.is_default));

    if let Some(value) = entry_obj
        .get("supports_parallel_tool_calls")
        .filter(|value| value.is_boolean())
        .cloned()
    {
        entry_obj.insert("supportsParallelToolCalls".to_string(), value);
    }
    if let Some(value) = entry_obj.get("additional_speed_tiers").cloned() {
        entry_obj.insert("additionalSpeedTiers".to_string(), value);
    }
    if let Some(value) = entry_obj.get("service_tiers").cloned() {
        entry_obj.insert("serviceTiers".to_string(), value);
    }
    if let Some(value) = entry_obj.get("default_service_tier").cloned() {
        entry_obj.insert("defaultServiceTier".to_string(), value);
    }
    if let Some(value) = entry_obj.get("availability_nux").cloned() {
        entry_obj.insert("availabilityNux".to_string(), value);
    }
    if let Some(value) = entry_obj.get("upgrade_info").cloned() {
        entry_obj.insert("upgradeInfo".to_string(), value);
    }
}

fn codex_catalog_input_modalities(
    model: &str,
    declared_modalities: Option<&[String]>,
) -> Vec<String> {
    let modalities = match image_input_capability_from_modalities(model, declared_modalities) {
        ImageInputCapability::Unsupported => &["text"][..],
        ImageInputCapability::Supported | ImageInputCapability::Unknown => &["text", "image"][..],
    };
    modalities.iter().map(|item| (*item).to_string()).collect()
}

fn codex_catalog_model_entry(
    template: &Value,
    spec: &CodexCatalogModelSpec,
    priority: usize,
    profile: CodexCatalogToolProfile,
    _default_context_window: u64,
) -> Value {
    let mut entry = template.clone();
    let Some(entry_obj) = entry.as_object_mut() else {
        return json!({});
    };

    entry_obj.insert("slug".to_string(), json!(spec.model));
    entry_obj.insert("model".to_string(), json!(spec.model));
    if let Some(upstream_model) = &spec.upstream_model {
        entry_obj.insert("upstreamModel".to_string(), json!(upstream_model));
        entry_obj.insert("upstream_model".to_string(), json!(upstream_model));
    }
    entry_obj.insert("display_name".to_string(), json!(spec.display_name));
    entry_obj.insert("description".to_string(), json!(spec.display_name));
    entry_obj.insert("context_window".to_string(), json!(spec.context_window));
    entry_obj.insert("max_context_window".to_string(), json!(spec.context_window));
    entry_obj.insert("priority".to_string(), json!(1000 + priority));
    if !codex_catalog_model_preserves_openai_service_tiers(&spec.model) {
        entry_obj.insert("additional_speed_tiers".to_string(), json!([]));
        entry_obj.insert("service_tiers".to_string(), json!([]));
    }
    entry_obj.insert("availability_nux".to_string(), Value::Null);
    entry_obj.insert("upgrade".to_string(), Value::Null);
    let input_modalities = if spec.text_only {
        vec!["text".to_string()]
    } else {
        codex_catalog_input_modalities(&spec.model, spec.input_modalities.as_deref())
    };
    entry_obj.insert("input_modalities".to_string(), json!(input_modalities));
    entry_obj.insert("inputModalities".to_string(), json!(input_modalities));
    // Codex may emit `detail=original` for image-capable routes. Chat-compatible
    // upstreams receive the best equivalent their schema supports (`high`) at
    // the shared media boundary, so this is an adapter capability rather than
    // a claim that the upstream accepts the Responses-only enum verbatim.
    let supports_adapted_original_detail = !spec.text_only;
    entry_obj.insert(
        "supports_image_detail_original".to_string(),
        json!(supports_adapted_original_detail),
    );
    entry_obj.insert(
        "supportsImageDetailOriginal".to_string(),
        json!(supports_adapted_original_detail),
    );
    if spec.text_only {
        entry_obj.insert("web_search_tool_type".to_string(), json!("text"));
        entry_obj.insert("webSearchToolType".to_string(), json!("text"));
    }
    apply_codex_model_reasoning_capability(entry_obj, spec.reasoning.as_ref());
    // The cloned template may describe a different transport. Explicit model
    // summary metadata is applied after the same-slug official merge.
    for field in REASONING_SUMMARY_PICKER_FIELDS[0] {
        entry_obj.remove(field);
    }
    if let Some(parallel) = spec.supports_parallel_tool_calls {
        entry_obj.insert("supports_parallel_tool_calls".to_string(), json!(parallel));
    }
    project_codex_desktop_model_fields(entry_obj, spec);

    if profile != CodexCatalogToolProfile::ProxyChat {
        // 原生 `/responses` 网关通常不支持 OpenAI freeform `apply_patch`
        // 与 hosted web_search。这里使用 shell_command 编辑，并保留 Codex
        // 必需的 base_instructions。
        for key in [
            "apply_patch_tool_type",
            "web_search_tool_type",
            "webSearchToolType",
            "tools",
            "model_messages",
        ] {
            entry_obj.remove(key);
        }
        entry_obj.insert("shell_type".to_string(), json!("shell_command"));

        if let Some(base_instructions) = spec
            .base_instructions
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            entry_obj.insert("base_instructions".to_string(), json!(base_instructions));
        }
    }

    // Native profiles remove `model_messages`, so check the instruction
    // contract after projection as well as when loading a runtime template.
    fill_template_fields_from_static(&mut entry);
    entry
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexCatalogModelSpec {
    model: String,
    upstream_model: Option<String>,
    display_name: String,
    context_window: u64,
    text_only: bool,
    is_default: bool,
    supports_parallel_tool_calls: Option<bool>,
    input_modalities: Option<Vec<String>>,
    base_instructions: Option<String>,
    reasoning: Option<crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability>,
    /// P2：reasoning 能力指纹（与请求/Sub-Agent/inspect 同源，四层一致）。
    reasoning_fingerprint: String,
    /// P2：reasoning 能力来源（user_config/detection/library/builtin/official/unknown）。
    reasoning_source: String,
    sort_index: Option<u32>,
}

/// 为 Codex 多 Agent 工具的模型说明生成稳定排序键。
///
/// Codex 0.137.0 的 `spawn_agent` 工具说明最多只展示前 5 个 picker-visible 模型；
/// 如果完全沿用 DB 顺序，DeepSeek 往往排在 OpenAI/Spark/Qwen 后面而被截断。
/// 这里仅调整 catalog priority/展示顺序，不改变模型可用性、默认模型、路由或统计归属。
fn codex_catalog_model_priority_key(
    spec: &CodexCatalogModelSpec,
    original_index: usize,
) -> (u8, usize) {
    let model = spec.model.to_ascii_lowercase();
    let provider_rank = if spec.is_default {
        0
    } else if model.contains("qwen") {
        1
    } else if model.contains("deepseek") {
        2
    } else if model.contains("codex-spark") || model.contains("spark") {
        3
    } else {
        4
    };

    (provider_rank, original_index)
}

/// 读取用户在 CCSwitchMulti 中选择的 Codex 子 Agent 候选模型顺序。
fn codex_spawn_agent_model_priority(settings: &Value) -> Vec<String> {
    let Some(items) = read_catalog(settings)
        .and_then(|catalog| {
            catalog
                .get("spawnAgentModels")
                .or_else(|| catalog.get("spawn_agent_models"))
        })
        .and_then(|value| value.as_array())
    else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    items
        .iter()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .filter(|model| seen.insert(model.to_ascii_lowercase()))
        .take(5)
        .map(ToString::to_string)
        .collect()
}

/// 查找模型在用户选择的子 Agent 候选列表中的位置，大小写差异不影响匹配。
fn codex_spawn_agent_model_priority_index(priority: &[String], model: &str) -> Option<usize> {
    priority
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(model))
}

/// 按 Codex 工具说明展示限制重排 catalog 条目。
///
/// 返回值保留所有模型，只让跨 provider 的代表模型进入前 5，避免 DeepSeek 只因为
/// priority 靠后而不出现在 `spawn_agent` 的 Available model overrides 文本里。
fn sort_codex_catalog_specs_for_picker(
    specs: Vec<CodexCatalogModelSpec>,
    spawn_agent_model_priority: &[String],
) -> Vec<CodexCatalogModelSpec> {
    let mut indexed_specs = specs.into_iter().enumerate().collect::<Vec<_>>();
    indexed_specs.sort_by_key(|(original_index, spec)| {
        // 优先级1: 用户设置的 sortIndex（数字越小越靠前）
        if let Some(sort_idx) = spec.sort_index {
            return (0_u8, sort_idx as usize, *original_index);
        }

        // 优先级2: spawn_agent_model_priority 列表
        if let Some(priority_index) =
            codex_spawn_agent_model_priority_index(spawn_agent_model_priority, &spec.model)
        {
            return (1_u8, priority_index, *original_index);
        }

        // 优先级3: 默认供应商排序逻辑
        let (provider_rank, fallback_index) =
            codex_catalog_model_priority_key(spec, *original_index);
        (
            provider_rank.saturating_add(2),
            fallback_index,
            *original_index,
        )
    });
    indexed_specs.into_iter().map(|(_, spec)| spec).collect()
}

/// 读取 Codex 官方模型缓存（models 数组）。
///
/// CC Switch 接管后会把路由目录写进 models_cache.json（etag 标记为 CC_SWITCH 拥有），
/// 官方原始档位在 backup 文件里。此处与 enrich_codex_catalog_with_official_metadata
/// 保持同一选择逻辑：当前 cache 或 backup 带 CCSM 所有权标记时都不能作为官方来源。
/// 合并顺序为 CCSM 随包基线、OpenAI/Codex 公共目录缓存、本机可信官方 cache/backup、
/// 当前 Codex CLI bundled；后面的本机运行时来源覆盖同 ID，公共目录仍可补充未来模型。
/// 单个来源读取或解析失败时，继续使用其余可信来源。
///
/// P2：公开给 reasoning resolver 作为 official 来源（仅未知平台生效）。
pub fn codex_official_models_cache() -> Option<Vec<Value>> {
    codex_official_models_snapshot().map(|models| models.to_vec())
}

pub(crate) fn codex_official_models_snapshot() -> Option<Arc<[Value]>> {
    current_official_models_snapshot().1
}

pub(crate) fn official_models_revision() -> Option<OfficialModelsRevision> {
    current_official_models_snapshot().0
}

pub(crate) fn current_official_models_snapshot(
) -> (Option<OfficialModelsRevision>, Option<Arc<[Value]>>) {
    let mut cache = CODEX_OFFICIAL_MODELS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    load_official_models_snapshot(&mut cache, OfficialModelsPaths::current)
}

fn load_official_models_snapshot(
    cache: &mut Vec<OfficialModelsSnapshot>,
    resolve_paths: impl Fn() -> OfficialModelsPaths,
) -> (Option<OfficialModelsRevision>, Option<Arc<[Value]>>) {
    let paths = resolve_paths();
    let revision = official_models_source_revision(&paths);
    if let Some((_, models)) = cache
        .iter()
        .find(|(cached_revision, _)| revision.as_ref() == Some(cached_revision))
    {
        return (revision, models.clone());
    }

    // File read errors can be transient even when metadata is available.
    // Malformed JSON still has a stable revision and contributes no models.
    let local = read_official_model_cache(&paths.codex_home.join(CODEX_MODELS_CACHE_FILENAME));
    let backup =
        read_official_model_cache(&paths.codex_home.join(CODEX_MODELS_CACHE_BACKUP_FILENAME));
    let public = read_official_model_cache(&paths.public);
    let bundled = load_codex_bundled_models_at(&paths.codex_home);
    #[cfg(test)]
    OFFICIAL_MODELS_MERGES.with(|count| count.set(count.get() + 1));
    let models = official_models_with_bundled_fallback(
        local.as_ref().ok().and_then(Option::as_ref),
        backup.as_ref().ok().and_then(Option::as_ref),
        load_codex_packaged_official_models().as_deref(),
        public
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|cache| cache.get("models"))
            .and_then(Value::as_array)
            .map(Vec::as_slice),
        bundled.as_deref(),
    )
    .map(Arc::from);

    let stable_revision = revision.filter(|revision| {
        local.is_ok()
            && backup.is_ok()
            && public.is_ok()
            && paths == resolve_paths()
            && official_models_source_revision(&paths).as_ref() == Some(revision)
    });
    if let Some(revision) = stable_revision.as_ref() {
        cache.retain(|(cached_revision, _)| cached_revision.paths != revision.paths);
        cache.push((revision.clone(), models.clone()));
        if cache.len() > OFFICIAL_MODELS_CACHE_CAPACITY {
            cache.remove(0);
        }
    }
    (stable_revision, models)
}

fn read_official_model_cache(path: &Path) -> std::io::Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn official_models_source_revision(paths: &OfficialModelsPaths) -> Option<OfficialModelsRevision> {
    #[cfg(not(test))]
    let consumer = {
        let declared = current_codex_runtime_declaration(&paths.codex_home.join("config.toml"))?;
        let context = current_codex_consumer_context_for_dir(declared, paths.codex_home.clone());
        if let Some(key) = context.key {
            key.executable_stamp.revision?;
            for (path, stamp) in &key.package_stamps {
                match stamp {
                    Some(stamp) => {
                        stamp.revision?;
                    }
                    None => {
                        if FileRevision::read_optional(path)?.is_some() {
                            return None;
                        }
                    }
                }
            }
            let cache = CODEX_CONSUMER_PROFILE_CACHE.try_lock().ok()?;
            let now = std::time::Instant::now();
            let attempted_at = cache
                .as_ref()
                .filter(|profile| profile.is_current(&key, now))
                .map(|profile| profile.attempted_at);
            Some((key, attempted_at))
        } else {
            None
        }
    };

    Some(OfficialModelsRevision {
        paths: paths.clone(),
        local: FileRevision::read_optional(&paths.codex_home.join(CODEX_MODELS_CACHE_FILENAME))?,
        backup: FileRevision::read_optional(
            &paths.codex_home.join(CODEX_MODELS_CACHE_BACKUP_FILENAME),
        )?,
        public: FileRevision::read_optional(&paths.public)?,
        #[cfg(not(test))]
        consumer,
    })
}

pub(crate) fn load_codex_packaged_official_models() -> Option<Vec<Value>> {
    serde_json::from_str::<Value>(include_str!(
        "resources/codex_official_models_fallback.json"
    ))
    .ok()?
    .get("models")?
    .as_array()
    .cloned()
}

fn official_models_with_bundled_fallback(
    existing_cache: Option<&Value>,
    backup_cache: Option<&Value>,
    packaged_models: Option<&[Value]>,
    public_models: Option<&[Value]>,
    bundled_models: Option<&[Value]>,
) -> Option<Vec<Value>> {
    let trusted_backup = backup_cache.filter(|cache| !codex_models_cache_is_cc_switch_owned(cache));
    let official_cache = existing_cache
        .filter(|cache| !codex_models_cache_is_cc_switch_owned(cache))
        .or(trusted_backup);
    let mut models = packaged_models
        .map(|models| models.to_vec())
        .unwrap_or_default();
    let mut model_indexes = HashMap::new();
    for (index, model) in models.iter().enumerate() {
        if let Some(model_id) = codex_model_stable_id(model) {
            model_indexes.insert(model_id, index);
        }
    }
    /// Overlay local runtime entries by stable id: replace same-slug entries in
    /// place and append ids the current source is the first to know about.
    fn overlay_local_models(
        models: &mut Vec<Value>,
        model_indexes: &mut HashMap<String, usize>,
        overlays: &[Value],
    ) {
        for overlay in overlays {
            let Some(model_id) = codex_model_stable_id(overlay) else {
                continue;
            };
            if let Some(index) = model_indexes.get(&model_id).copied() {
                models[index] = overlay.clone();
            } else {
                model_indexes.insert(model_id, models.len());
                models.push(overlay.clone());
            }
        }
    }

    // Precedence is base -> local trusted cache/backup -> refreshed public
    // snapshot -> current Codex runtime (bundled). A successfully refreshed
    // public snapshot is newer than the local cache/backup, yet it may omit
    // picker-only fields that a trusted local snapshot still carries, so it is
    // merged instead of replacing those entries. The bundled runtime catalog is
    // the newest on-machine source: it keeps its metadata and is appended for
    // ids only it knows about, while the public catalog still contributes
    // future ids it lists before it.
    match official_cache.and_then(|cache| cache.get("models")) {
        Some(Value::Array(rows)) => overlay_local_models(&mut models, &mut model_indexes, rows),
        Some(Value::Object(rows)) => {
            // Older caches also use an object keyed by model ID.
            for (id, row) in rows {
                if !row.is_object() {
                    continue;
                }
                let mut row = row.clone();
                if codex_model_stable_id(&row).is_none() {
                    row["slug"] = json!(id);
                }
                overlay_local_models(&mut models, &mut model_indexes, &[row]);
            }
        }
        _ => {}
    }
    for overlay in public_models.into_iter().flatten() {
        let Some(model_id) = codex_model_stable_id(overlay) else {
            continue;
        };
        if let Some(index) = model_indexes.get(&model_id).copied() {
            models[index] = merge_public_official_model_metadata(&models[index], overlay);
        } else {
            model_indexes.insert(model_id, models.len());
            models.push(overlay.clone());
        }
    }
    if let Some(bundled_models) = bundled_models {
        overlay_local_models(&mut models, &mut model_indexes, bundled_models);
    }
    // Codex's external model parser has a hard instruction-source contract,
    // but older official caches (and public snapshots) predate that contract.
    // Normalize every source before it can become the authority used by
    // catalog projection or cache restoration. The static template only
    // backfills parser-required fields and never replaces valid metadata.
    for model in &mut models {
        fill_template_fields_from_static(model);
    }
    (!models.is_empty()).then_some(models)
}

/// A public `models.json` entry is authoritative for fields it explicitly
/// carries, while a missing key means the public schema did not make a claim.
/// Preserve trusted local metadata in that latter case instead of treating an
/// incomplete newer entry as a deletion.
fn merge_public_official_model_metadata(existing: &Value, public: &Value) -> Value {
    let (Some(existing), Some(public)) = (existing.as_object(), public.as_object()) else {
        return public.clone();
    };
    let mut merged = existing.clone();
    for (key, value) in public {
        if value.is_null() && matches!(key.as_str(), "model_specialty" | "modelSpecialty") {
            // The upstream catalog serializes this optional picker hint as
            // null for many models. That is absence, not an explicit request
            // to erase a richer trusted local value.
            continue;
        }
        merged.insert(key.clone(), value.clone());
    }
    Value::Object(merged)
}

fn codex_public_official_models_cache_path() -> PathBuf {
    crate::config::get_app_config_dir().join(CODEX_PUBLIC_OFFICIAL_MODELS_CACHE_FILENAME)
}

/// Read only the observable metadata of the independently owned public
/// catalog snapshot. This does not fall back to Codex's cache/backup: callers
/// use it to truthfully report whether an explicit public refresh retained an
/// old public snapshot.
pub(crate) fn codex_public_official_models_cache_snapshot() -> Option<(Option<String>, usize)> {
    let cache = read_json_file_if_exists(&codex_public_official_models_cache_path())
        .ok()
        .flatten()?;
    let models = cache.get("models")?.as_array()?;
    (!models.is_empty()).then(|| {
        (
            cache
                .get("fetched_at")
                .and_then(Value::as_str)
                .map(str::to_string),
            models.len(),
        )
    })
}

/// 公开官方目录最多每六小时刷新一次。目录缺失、损坏或没有时间戳时允许刷新；
/// 刷新失败仍由现有来源链保留最后一份可信目录，不会阻断本地投影。
pub(crate) fn codex_public_official_models_cache_needs_refresh() -> bool {
    let Some(cache) = read_json_file_if_exists(&codex_public_official_models_cache_path())
        .ok()
        .flatten()
    else {
        return true;
    };
    if cache
        .get("models")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return true;
    }
    let Some(fetched_at) = cache.get("fetched_at").and_then(Value::as_str) else {
        return true;
    };
    let Some(fetched_at) = chrono::DateTime::parse_from_rfc3339(fetched_at).ok() else {
        return true;
    };
    chrono::Utc::now()
        .signed_duration_since(fetched_at)
        .num_seconds()
        >= CODEX_PUBLIC_OFFICIAL_MODELS_CACHE_MAX_AGE_SECS
}

fn public_catalog_models_changed(previous: &[Value], next: &[Value]) -> bool {
    if previous == next {
        return false;
    }
    if previous.len() != next.len() {
        return true;
    }

    // The public overlay applies rows in order within each model ID, so
    // swapping two entries for the same ID can change the resolved metadata.
    fn by_model(models: &[Value]) -> HashMap<Option<String>, Vec<&Value>> {
        let mut rows = HashMap::<_, Vec<_>>::new();
        for model in models {
            rows.entry(codex_model_stable_id(model))
                .or_default()
                .push(model);
        }
        rows
    }
    by_model(previous) != by_model(next)
}

pub(crate) fn store_codex_public_official_models_cache(
    models: &[Value],
) -> Result<(bool, String), AppError> {
    let path = codex_public_official_models_cache_path();
    let previous = read_json_file_if_exists(&path).ok().flatten();
    let previous_models = previous
        .as_ref()
        .and_then(|cache| cache.get("models"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let changed = public_catalog_models_changed(previous_models, models);
    let fetched_at = current_utc_rfc3339_nanos();
    write_json_file(
        &path,
        &json!({
            "source": "https://github.com/openai/codex",
            "fetched_at": &fetched_at,
            "models": models,
        }),
    )?;
    Ok((changed, fetched_at))
}

fn codex_catalog_model_specs(settings: &Value, config_text: &str) -> Vec<CodexCatalogModelSpec> {
    let source_models = CatalogModelIndex::new(settings);
    codex_catalog_model_specs_with_compiled_reasoning(settings, &source_models, config_text, None)
}

type CompiledReasoning = std::collections::HashMap<
    String,
    Option<crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability>,
>;

/// Compiled Unknown is authoritative too: a matching official slug must never
/// supply capabilities for a different routed provider. Ordinary provider
/// projections retain the existing enrichment behavior when no capability was
/// resolved, but publication/readback share the compiler-owned boundary.
fn codex_catalog_reasoning_authoritative_ids(
    specs: &[CodexCatalogModelSpec],
    compiled_reasoning: Option<&CompiledReasoning>,
) -> HashSet<String> {
    specs
        .iter()
        .filter(|spec| compiled_reasoning.is_some() || spec.reasoning.is_some())
        .map(|spec| spec.model.to_ascii_lowercase())
        .collect()
}

fn compiled_reasoning_for_projection(
    settings: &Value,
    artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
) -> Result<CompiledReasoning, AppError> {
    #[cfg(test)]
    CODEX_PROJECTION_REASONING_DERIVATIONS.with(|count| count.set(count.get() + 1));

    // Live config/auth may be merged after compilation, but the canonical
    // catalog and dependency identity must still be exactly those compiled.
    let projection_fingerprint = artifact
        .projection_settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
        .ok_or_else(|| {
            AppError::Message(
                "Codex MultiRouter compiler artifact dependency identity is missing".into(),
            )
        })?;
    if projection_fingerprint != artifact.dependency_fingerprint {
        return Err(AppError::Message(
            "Codex MultiRouter compiler artifact dependency identity is stale".into(),
        ));
    }
    if settings.get("modelCatalog") != artifact.projection_settings.get("modelCatalog")
        || settings.get("codexRoutingProjection")
            != artifact.projection_settings.get("codexRoutingProjection")
    {
        return Err(AppError::Message(
            "Codex MultiRouter compiler artifact does not match current catalog".into(),
        ));
    }
    let rows = catalog_models(settings)
        .ok_or_else(|| AppError::Message("Codex MultiRouter compiled catalog is missing".into()))?;
    let compiled_visible_models = artifact
        .compiled
        .model_catalog
        .iter()
        .map(|model| model.visible_model.clone())
        .collect::<Vec<_>>();
    let compiled_count = artifact.compiled.model_catalog.len();
    let orchestration_models = artifact.orchestration_models();
    if artifact.compiled.visible_models != compiled_visible_models
        || rows.len() != compiled_count + orchestration_models.len()
        || rows[compiled_count..] != *orchestration_models
    {
        return Err(AppError::Message(
            "Codex MultiRouter compiled catalog identity is inconsistent".into(),
        ));
    }

    let mut reasoning = CompiledReasoning::new();
    let mut identities = HashSet::new();
    for (row, compiled) in rows[..compiled_count]
        .iter()
        .zip(&artifact.compiled.model_catalog)
    {
        if row.get("model").and_then(Value::as_str) != Some(compiled.visible_model.as_str())
            || row.get("upstreamModel").and_then(Value::as_str)
                != Some(compiled.upstream_model.as_str())
            || row.get("reasoning") != compiled.capability_summary.reasoning.as_ref()
            || REASONING_SUMMARY_PICKER_FIELDS
                .map(|fields| declared_reasoning_summary_field(row, fields))
                != [
                    compiled
                        .capability_summary
                        .reasoning_summary_format
                        .as_deref(),
                    compiled
                        .capability_summary
                        .default_reasoning_summary
                        .as_deref(),
                ]
        {
            return Err(AppError::Message(
                "Codex MultiRouter compiled model evidence differs from projection".into(),
            ));
        }
        let capability = compiled
            .capability_summary
            .reasoning
            .as_ref()
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| {
                AppError::Message(
                    "Codex MultiRouter compiled reasoning capability is malformed".into(),
                )
            })?;
        if !identities.insert(compiled.visible_model.to_ascii_lowercase()) {
            return Err(AppError::Message(
                "Codex MultiRouter compiled model identity is duplicated".into(),
            ));
        }
        reasoning.insert(compiled.visible_model.clone(), capability);
    }
    // These aliases were independently derived from the private, validated
    // orchestration snapshot at artifact construction. They deliberately have
    // no native reasoning contract: never resolve them against loopback or
    // attach a role/provider's capability without an explicit compiler model.
    for row in orchestration_models {
        let model = row
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .ok_or_else(|| {
                AppError::Message(
                    "Codex MultiRouter orchestration model identity is missing".into(),
                )
            })?;
        if !identities.insert(model.to_ascii_lowercase()) {
            return Err(AppError::Message(
                "Codex MultiRouter compiled model identity is duplicated".into(),
            ));
        }
        reasoning.insert(model.to_string(), None);
    }
    Ok(reasoning)
}

fn codex_catalog_model_specs_with_compiled_reasoning(
    settings: &Value,
    source_models: &CatalogModelIndex<'_>,
    config_text: &str,
    compiled_reasoning: Option<&CompiledReasoning>,
) -> Vec<CodexCatalogModelSpec> {
    let models = source_models.models();
    if models.is_empty() {
        return Vec::new();
    }

    let default_context_window =
        extract_codex_top_level_u64(config_text, "model_context_window").unwrap_or(128_000);
    let provider_context_window = crate::codex_context::explicit_context_window(
        settings,
        &[
            "contextWindow",
            "context_window",
            "modelContextWindow",
            "model_context_window",
        ],
    );
    let default_model = extract_codex_top_level_string(config_text, "model");
    let mut specs = Vec::with_capacity(models.len());
    let is_projection = settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .is_some();
    let official_models = if is_projection || compiled_reasoning.is_none() {
        codex_official_models_snapshot().unwrap_or_default()
    } else {
        Arc::default()
    };
    // The cache can change ownership during publication. Use the same normalized
    // official rows as catalog enrichment so moving or rebuilding the backup
    // cannot change a Router model's default context window during readback.
    let cached_context_windows = if is_projection {
        official_models
            .iter()
            .filter_map(|row| {
                Some((
                    codex_model_stable_id(row)?,
                    crate::codex_context::explicit_context_window(
                        row,
                        &["context_window", "contextWindow"],
                    )?,
                ))
            })
            .collect()
    } else {
        codex_cached_model_context_windows()
    };
    let standalone_reasoning = compiled_reasoning.is_none().then(|| {
        let mut resolver_settings = settings.clone();
        if !config_text.trim().is_empty() {
            resolver_settings["config"] = json!(config_text);
        }
        if is_projection {
            if let Some(mut document) = resolver_settings
                .get("config")
                .and_then(Value::as_str)
                .and_then(|config| config.parse::<DocumentMut>().ok())
            {
                if codex_document_uses_multi_router(&document) {
                    remove_active_codex_provider_models(&mut document);
                    resolver_settings["config"] = json!(document.to_string());
                }
            }
        }
        let platform =
            crate::reasoning_capabilities::provider_metadata::detect_platform_from_settings(
                &resolver_settings,
            );
        let library = crate::reasoning_capabilities::catalog::global_library();
        (resolver_settings, platform, library)
    });

    for model_config in models {
        let Some(model) = model_config
            .get("model")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|model| !model.is_empty())
        else {
            continue;
        };

        if model_config
            .get("enabled")
            .and_then(Value::as_bool)
            .is_some_and(|enabled| !enabled)
        {
            continue;
        }

        // The picker must expose only identities the runtime can resolve
        // uniquely. In particular an excluded/case-variant duplicate cannot
        // be bypassed by taking the first row. The shared reader still keeps
        // distinct public aliases (including compiler-owned provider aliases)
        // separate even when they bind to the same upstream model.
        if !matches!(source_models.lookup(model), CatalogModelLookup::Found(_)) {
            continue;
        }

        let display_name = model_config
            .get("displayName")
            .or_else(|| model_config.get("display_name"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(model);
        let upstream_model = model_config
            .get("upstreamModel")
            .or_else(|| model_config.get("upstream_model"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|upstream_model| !upstream_model.is_empty() && *upstream_model != model)
            .map(ToString::to_string);
        let context_window = crate::codex_context::explicit_context_window(
            model_config,
            &["contextWindow", "context_window"],
        )
        .or(provider_context_window)
        .or_else(|| {
            if is_projection {
                cached_context_windows.get(&model.to_ascii_lowercase())
            } else {
                cached_context_windows.get(model)
            }
            .copied()
        })
        .unwrap_or(default_context_window);

        let text_only = codex_routing_capabilities_for_model(settings, model)
            .and_then(codex_catalog_capabilities_are_text_only)
            .or_else(|| {
                codex_catalog_capabilities_are_text_only(codex_catalog_model_capabilities(
                    model_config,
                ))
            })
            .unwrap_or_else(|| codex_catalog_model_name_is_text_only(model));
        let supports_parallel_tool_calls = model_config
            .get("supportsParallelToolCalls")
            .or_else(|| model_config.get("supports_parallel_tool_calls"))
            .and_then(|value| value.as_bool());
        let input_modalities = model_config
            .get("inputModalities")
            .or_else(|| model_config.get("input_modalities"))
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|items| !items.is_empty());
        let input_modalities = input_modalities.or_else(|| {
            let supports_image = model_config
                .get("supportsImage")
                .or_else(|| model_config.get("supports_image"))
                .or_else(|| model_config.get("vision"))
                .or_else(|| model_config.get("supportsImageDetailOriginal"))
                .or_else(|| model_config.get("supports_image_detail_original"))
                .and_then(|value| value.as_bool())?;
            supports_image.then(|| vec!["text".to_string(), "image".to_string()])
        });
        let base_instructions = model_config
            .get("baseInstructions")
            .or_else(|| model_config.get("base_instructions"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string);
        // P2：catalog 投影与请求/Sub-Agent/inspect 走同一 resolver 核心，保证同一模型
        // 四层 fingerprint 一致。草稿/已保存 Provider 的 base_url 会提供平台上下文，
        // 让 OpenRouter/vLLM 的维护能力库条目也能命中；没有平台上下文时仍保持
        // provider-agnostic 行为。detection=None（静态投影不读 TTL 检测缓存）。
        // 若 catalog 模型名是别名、上游模型名命中不同来源，则用上游名重试一次。
        let (reasoning, reasoning_fingerprint, reasoning_source) =
            if let Some((resolver_settings, platform, library)) = &standalone_reasoning {
                let resolved = resolve_codex_model_capability_for_indexed_settings(
                    resolver_settings,
                    source_models,
                    *platform,
                    model,
                    library.as_deref(),
                    &official_models,
                );
                (
                    resolved.capability,
                    resolved.fingerprint,
                    resolved.source.as_str().to_string(),
                )
            } else {
                // This typed map comes from a fresh compiler artifact, not a
                // forgeable persisted projection marker. Never re-resolve target
                // evidence against MultiRouter's loopback transport.
                let reasoning = compiled_reasoning
                    .and_then(|reasoning| reasoning.get(model))
                    .cloned()
                    .flatten();
                let fingerprint = reasoning.as_ref().map_or_else(String::new, |capability| {
                    crate::proxy::providers::codex_reasoning::capability_fingerprint(capability)
                });
                let source = reasoning
                    .as_ref()
                    .and_then(|capability| capability.source.clone())
                    .unwrap_or_else(|| "unknown".to_string());
                (reasoning, fingerprint, source)
            };

        let sort_index = model_config
            .get("sortIndex")
            .or_else(|| model_config.get("sort_index"))
            .and_then(|value| value.as_u64())
            .and_then(|value| u32::try_from(value).ok());

        specs.push(CodexCatalogModelSpec {
            model: model.to_string(),
            upstream_model,
            display_name: display_name.to_string(),
            context_window,
            text_only,
            is_default: default_model
                .as_deref()
                .is_some_and(|default_model| default_model.eq_ignore_ascii_case(model)),
            supports_parallel_tool_calls,
            input_modalities,
            base_instructions,
            reasoning,
            reasoning_fingerprint,
            reasoning_source,
            sort_index,
        });
    }

    // A compiled router already owns the complete picker order. Sub-agent
    // priority and provider heuristics must not silently reorder that projection.
    let mut specs = if is_projection {
        specs
    } else {
        sort_codex_catalog_specs_for_picker(specs, &codex_spawn_agent_model_priority(settings))
    };

    if default_model.is_none() {
        if let Some(first) = specs.first_mut() {
            first.is_default = true;
        }
    }

    specs
}

fn find_codex_model_template(catalog: &Value) -> Option<Value> {
    catalog
        .get("models")
        .and_then(|models| models.as_array())
        .and_then(|models| {
            models.iter().find(|model| {
                model.get("slug").and_then(|slug| slug.as_str())
                    == Some(CODEX_MODEL_CATALOG_TEMPLATE_SLUG)
            })
        })
        .cloned()
}

fn load_codex_model_template_from_cache() -> Result<Option<Value>, AppError> {
    let path = get_codex_config_dir().join(CODEX_MODELS_CACHE_FILENAME);
    if !path.exists() {
        return Ok(None);
    }

    let text = fs::read_to_string(&path).map_err(|e| AppError::io(&path, e))?;
    let catalog: Value = serde_json::from_str(&text).map_err(|e| AppError::json(&path, e))?;
    Ok(find_codex_model_template(&catalog))
}

/// Fixed candidates for locating the `codex` CLI when it is not on the process
/// PATH (common in GUI apps launched outside a terminal).
const CODEX_CLI_FIXED_CANDIDATES: &[&str] = &[
    "codex",                                // PATH (all platforms)
    "/opt/homebrew/bin/codex",              // macOS Apple Silicon Homebrew
    "/usr/local/bin/codex",                 // macOS Intel Homebrew / Linux
    "/home/linuxbrew/.linuxbrew/bin/codex", // Linux Homebrew
];

fn push_codex_cli_candidate(
    candidates: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    candidate: PathBuf,
) {
    let key = candidate.to_string_lossy().into_owned();
    if seen.insert(key) {
        candidates.push(candidate);
    }
}

fn push_existing_codex_cli_candidate(
    candidates: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    candidate: PathBuf,
) {
    if candidate.exists() {
        push_codex_cli_candidate(candidates, seen, candidate);
    }
}

fn push_codex_cli_candidates_from_version_dirs(
    candidates: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    versions_dir: PathBuf,
    suffix: &[&str],
) {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };

    let mut discovered = entries
        .filter_map(Result::ok)
        .map(|entry| {
            let mut candidate = entry.path();
            for component in suffix {
                candidate.push(component);
            }
            candidate
        })
        .filter(|candidate| candidate.exists())
        .collect::<Vec<_>>();

    // Prefer newer-looking version directories before older global installs.
    discovered.sort_by(|a, b| b.cmp(a));
    for candidate in discovered {
        push_codex_cli_candidate(candidates, seen, candidate);
    }
}

fn push_home_codex_cli_candidates(
    candidates: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    home: &Path,
) {
    for relative in [
        ".nvm/current/bin/codex",
        ".volta/bin/codex",
        ".asdf/shims/codex",
        ".local/share/mise/shims/codex",
        ".config/mise/shims/codex",
        ".local/bin/codex",
        ".npm-global/bin/codex",
        ".npm-packages/bin/codex",
        ".local/share/pnpm/codex",
        "Library/pnpm/codex",
    ] {
        push_existing_codex_cli_candidate(candidates, seen, home.join(relative));
    }

    push_codex_cli_candidates_from_version_dirs(
        candidates,
        seen,
        home.join(".nvm/versions/node"),
        &["bin", "codex"],
    );
    push_codex_cli_candidates_from_version_dirs(
        candidates,
        seen,
        home.join(".local/share/fnm/node-versions"),
        &["installation", "bin", "codex"],
    );
    push_codex_cli_candidates_from_version_dirs(
        candidates,
        seen,
        home.join("Library/Application Support/fnm/node-versions"),
        &["installation", "bin", "codex"],
    );
}

fn push_env_codex_cli_candidates(candidates: &mut Vec<PathBuf>, seen: &mut HashSet<String>) {
    for (env_key, suffix) in [
        ("NPM_CONFIG_PREFIX", &["bin", "codex"][..]),
        ("VOLTA_HOME", &["bin", "codex"][..]),
        ("ASDF_DATA_DIR", &["shims", "codex"][..]),
        ("MISE_DATA_DIR", &["shims", "codex"][..]),
        ("PNPM_HOME", &["codex"][..]),
    ] {
        let Some(prefix) = std::env::var_os(env_key) else {
            continue;
        };
        let mut candidate = PathBuf::from(prefix);
        for component in suffix {
            candidate.push(component);
        }
        push_existing_codex_cli_candidate(candidates, seen, candidate);
    }

    if let Some(nvm_dir) = std::env::var_os("NVM_DIR") {
        push_codex_cli_candidates_from_version_dirs(
            candidates,
            seen,
            PathBuf::from(nvm_dir).join("versions/node"),
            &["bin", "codex"],
        );
    }

    if let Some(fnm_dir) = std::env::var_os("FNM_DIR") {
        push_codex_cli_candidates_from_version_dirs(
            candidates,
            seen,
            PathBuf::from(fnm_dir).join("node-versions"),
            &["installation", "bin", "codex"],
        );
    }

    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let npm_dir = PathBuf::from(appdata).join("npm");
            for name in ["codex.cmd", "codex.exe", "codex"] {
                push_existing_codex_cli_candidate(candidates, seen, npm_dir.join(name));
            }
        }
    }
}

fn discovered_codex_cli_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    for candidate in CODEX_CLI_FIXED_CANDIDATES {
        push_codex_cli_candidate(&mut candidates, &mut seen, PathBuf::from(candidate));
    }

    push_env_codex_cli_candidates(&mut candidates, &mut seen);
    push_home_codex_cli_candidates(&mut candidates, &mut seen, &get_home_dir());

    candidates
}

#[cfg(any(windows, test))]
fn windows_store_codex_package_version(name: &str) -> Option<[u16; 4]> {
    let (package_name, rest) = name.split_once('_')?;
    if !package_name.eq_ignore_ascii_case("OpenAI.Codex") {
        return None;
    }
    let (version, _) = rest.split_once('_')?;
    let mut fields = version.split('.');
    let version = [
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    fields.next().is_none().then_some(version)
}

#[cfg(any(windows, test))]
fn resolve_windows_store_codex_cli(mut packages: Vec<([u16; 4], PathBuf)>) -> Option<PathBuf> {
    packages.sort_unstable_by(|(left_version, left), (right_version, right)| {
        right_version
            .cmp(left_version)
            .then_with(|| left.cmp(right))
    });
    for (_, root) in packages.into_iter().filter(|(_, root)| root.is_absolute()) {
        for layout in [
            "app/resources/codex-cli/bin/codex.exe",
            "app/resources/codex.exe",
        ] {
            if let Some(executable) = resolve_codex_cli_candidate(&root.join(layout), true) {
                return Some(executable);
            }
        }
    }
    None
}

#[cfg(all(windows, not(test)))]
fn discover_windows_store_codex_cli() -> Option<PathBuf> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    // Package roots are registered per user, even when WindowsApps cannot be
    // enumerated by the current process. Only the stable Codex package owns
    // these bundled CLI layouts.
    let repository = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages")
        .ok()?;
    let packages = repository
        .enum_keys()
        .filter_map(Result::ok)
        .filter_map(|name| {
            let version = windows_store_codex_package_version(&name)?;
            let entry = repository.open_subkey(&name).ok()?;
            let root = entry
                .get_value::<std::ffi::OsString, _>("PackageRootFolder")
                .ok()?;
            Some((version, PathBuf::from(root)))
        })
        .collect();
    resolve_windows_store_codex_cli(packages)
}

/// The app's runtime declaration wins over an unrelated terminal installation.
/// Invalid declarations yield no candidate, including for other CLI consumers
/// (plugin health and session coordination), instead of executing a relative
/// command or falling through to an unrelated installation.
pub(crate) fn codex_cli_candidates() -> Vec<PathBuf> {
    let explicit = std::env::var_os("CODEX_CLI_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            fs::read_to_string(get_codex_config_path())
                .ok()
                .as_deref()
                .and_then(declared_codex_runtime)
                .map(|declared| declared.executable)
        });
    match explicit {
        Some(path) => resolve_codex_cli_candidate(&path, true)
            .into_iter()
            .collect(),
        None => discovered_codex_cli_candidates(),
    }
}

fn parse_codex_desktop_version(version: &str) -> Option<Vec<u32>> {
    let components = version
        .trim()
        .split('.')
        .map(str::parse)
        .collect::<Result<Vec<u32>, _>>()
        .ok()?;
    is_codex_desktop_version(&components).then_some(components)
}

fn is_codex_desktop_version(version: &[u32]) -> bool {
    // Desktop release trains use YY.MDD.build[.revision], not CLI semver.
    match version {
        [26..=99, date, _] | [26..=99, date, _, _] => {
            (1..=12).contains(&(date / 100)) && (1..=31).contains(&(date % 100))
        }
        _ => false,
    }
}

fn declared_codex_runtime(config_text: &str) -> Option<DeclaredCodexRuntime> {
    let config = config_text.parse::<toml::Value>().ok()?;
    let env = config.get("mcp_servers")?.get("node_repl")?.get("env")?;
    let executable = env.get("CODEX_CLI_PATH")?;
    Some(DeclaredCodexRuntime {
        executable: executable.as_str().map(PathBuf::from).unwrap_or_default(),
        desktop_version: env
            .get("BROWSER_USE_CODEX_APP_VERSION")
            .and_then(toml::Value::as_str)
            .and_then(parse_codex_desktop_version),
    })
}

fn codex_executable_stamp(path: &Path) -> Option<CodexExecutableStamp> {
    let metadata = fs::metadata(path).ok()?;
    metadata.is_file().then(|| CodexExecutableStamp {
        length: metadata.len(),
        modified: metadata.modified().ok(),
        revision: FileRevision::read(path),
    })
}

fn codex_cli_candidate_is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_codex_cli_on_paths(
    candidate: &Path,
    directories: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let extensions = ["exe", "cmd", "bat", "com"];
    for directory in directories
        .into_iter()
        .filter(|directory| directory.is_absolute())
    {
        #[cfg(windows)]
        if directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("WindowsApps")
                    && directory
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|parent| parent.to_str())
                        .is_some_and(|parent| parent.eq_ignore_ascii_case("Microsoft"))
            })
        {
            // The user execution-alias directory can contain an installer shim
            // instead of a CLI that supports `debug models --bundled`.
            continue;
        }
        let joined = directory.join(candidate);
        #[cfg(target_os = "windows")]
        if candidate.extension().is_none() {
            for extension in extensions {
                let executable = joined.with_extension(extension);
                if codex_cli_candidate_is_executable(&executable) {
                    return fs::canonicalize(executable).ok();
                }
            }
        }
        if codex_cli_candidate_is_executable(&joined) {
            return fs::canonicalize(joined).ok();
        }
    }
    None
}

fn resolve_codex_cli_candidate(candidate: &Path, explicit: bool) -> Option<PathBuf> {
    if candidate.is_absolute() {
        return codex_cli_candidate_is_executable(candidate)
            .then(|| fs::canonicalize(candidate).ok())
            .flatten();
    }
    // Explicit declarations must name an absolute executable file, not a PATH
    // command or a path whose meaning changes with the working directory.
    if explicit || candidate.components().count() != 1 {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    resolve_codex_cli_on_paths(candidate, std::env::split_paths(&path))
}

fn codex_executable_paths_match(left: &Path, right: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(target_os = "windows"))]
    {
        left == right
    }
}

/// The monitor runs only native binaries. A discovered PATH command or
/// launcher may be a script, even if it has an executable bit.
fn native_codex_compatibility_executable(candidate: &Path) -> Option<PathBuf> {
    use std::io::Read as _;

    let path = resolve_codex_cli_candidate(candidate, true)?;
    let mut header = [0; 4];
    fs::File::open(&path).ok()?.read_exact(&mut header).ok()?;
    let native = if cfg!(windows) {
        // The Windows Electron shell is Codex.exe or ChatGPT.exe. The CLI
        // and Desktop app-server use lowercase codex.exe.
        header.starts_with(b"MZ") && path.file_name().is_some_and(|name| name == "codex.exe")
    } else if cfg!(target_os = "macos") {
        matches!(
            u32::from_be_bytes(header),
            0xfeedface
                | 0xcefaedfe
                | 0xfeedfacf
                | 0xcffaedfe
                | 0xcafebabe
                | 0xbebafeca
                | 0xcafebabf
                | 0xbfbafeca
        )
    } else if cfg!(target_os = "linux") {
        &header == b"\x7fELF"
    } else {
        false
    };
    native.then_some(path)
}

fn codex_npm_platform_layout() -> Option<(&'static str, &'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some(("codex-win32-x64", "x86_64-pc-windows-msvc", "codex.exe")),
        ("windows", "aarch64") => {
            Some(("codex-win32-arm64", "aarch64-pc-windows-msvc", "codex.exe"))
        }
        ("macos", "x86_64") => Some(("codex-darwin-x64", "x86_64-apple-darwin", "codex")),
        ("macos", "aarch64") => Some(("codex-darwin-arm64", "aarch64-apple-darwin", "codex")),
        ("linux", "x86_64") => Some(("codex-linux-x64", "x86_64-unknown-linux-musl", "codex")),
        ("linux", "aarch64") => Some(("codex-linux-arm64", "aarch64-unknown-linux-musl", "codex")),
        _ => None,
    }
}

fn codex_compatibility_executable_from_npm_launcher(launcher: &Path) -> Option<PathBuf> {
    let (platform_package, target, binary_name) = codex_npm_platform_layout()?;
    let directory = launcher.parent()?;
    let filename = launcher.file_name()?.to_str()?;
    // Windows npm places codex.cmd beside node_modules. POSIX npm symlinks
    // bin/codex to the package's bin/codex.js and the resolver canonicalizes it.
    let package = if cfg!(windows) && filename.eq_ignore_ascii_case("codex.cmd") {
        directory.join("node_modules/@openai/codex")
    } else if filename == "codex.js" && directory.ends_with("@openai/codex/bin") {
        directory.parent()?.to_owned()
    } else {
        return None;
    };
    if !launcher.is_absolute() || !package.join("package.json").is_file() {
        return None;
    }

    // Match the official launcher order for nested, hoisted, and legacy npm
    // installations within this package's own module tree.
    [
        package.join("node_modules/@openai").join(platform_package),
        package.parent()?.join(platform_package),
        package,
    ]
    .into_iter()
    .find_map(|root| {
        native_codex_compatibility_executable(
            &root
                .join("vendor")
                .join(target)
                .join("bin")
                .join(binary_name),
        )
    })
}

fn standalone_codex_compatibility_executable(
    candidates: impl IntoIterator<Item = PathBuf>,
    desktop_executables: &[PathBuf],
) -> Option<PathBuf> {
    candidates
        .into_iter()
        .filter_map(|candidate| {
            native_codex_compatibility_executable(&candidate)
                .or_else(|| codex_compatibility_executable_from_npm_launcher(&candidate))
        })
        .find(|path| {
            !desktop_executables
                .iter()
                .any(|desktop| codex_executable_paths_match(path, desktop))
        })
}

fn desktop_codex_compatibility_executables(
    processes: Vec<crate::commands::CodexAppServerProcessDiagnostics>,
    installed: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut running = processes
        .into_iter()
        .filter(|process| process.is_app_server)
        .filter_map(|process| {
            let executable = native_codex_compatibility_executable(Path::new(
                process.executable_path.as_deref()?,
            ))?;
            let started_at = process
                .started_at
                .as_deref()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok());
            Some((started_at, process.pid, executable))
        })
        .collect::<Vec<_>>();
    running.sort_unstable_by(|left, right| (&right.0, right.1).cmp(&(&left.0, left.1)));
    running
        .into_iter()
        .map(|(_, _, executable)| executable)
        .chain(installed)
        .collect()
}

fn installed_codex_desktop_compatibility_executable() -> Option<PathBuf> {
    #[cfg(all(windows, not(test)))]
    if let Some(registered) = discover_windows_store_codex_cli()
        .and_then(|path| native_codex_compatibility_executable(&path))
    {
        return Some(registered);
    }

    let shell = crate::codex_desktop::find_platform_codex_executable()?;
    let directory = shell.parent()?;
    let (resources, executable) = if cfg!(target_os = "macos") {
        (directory.parent()?.join("Resources"), "codex")
    } else {
        (
            directory.join("resources"),
            if cfg!(windows) { "codex.exe" } else { "codex" },
        )
    };
    [
        resources.join("codex-cli/bin").join(executable),
        resources.join(executable),
    ]
    .into_iter()
    .filter_map(|path| native_codex_compatibility_executable(&path))
    .find(|path| !codex_executable_paths_match(path, &shell))
}

/// Return the standalone CLI and the Desktop app-server, preferring the verified
/// running process on Windows and falling back to the installed Desktop bundle.
pub(crate) fn codex_compatibility_executables() -> (Option<PathBuf>, Option<PathBuf>) {
    #[cfg(all(windows, not(test)))]
    let processes = crate::commands::query_codex_processes().0;
    #[cfg(not(all(windows, not(test))))]
    let processes = Vec::new();
    let desktop = desktop_codex_compatibility_executables(
        processes,
        installed_codex_desktop_compatibility_executable(),
    );
    let path = std::env::var_os("PATH");
    // Consider each PATH directory so a Desktop binary or unsupported shim
    // earlier in PATH does not hide a separate standalone installation.
    let on_path = path
        .iter()
        .flat_map(std::env::split_paths)
        .filter_map(|dir| resolve_codex_cli_on_paths(Path::new("codex"), [dir]));
    let fallback = std::iter::once_with(discovered_codex_cli_candidates)
        .flatten()
        .filter(|path| path.is_absolute())
        .filter_map(|path| resolve_codex_cli_candidate(&path, true));
    let cli = standalone_codex_compatibility_executable(on_path.chain(fallback), &desktop);
    (cli, desktop.into_iter().next())
}

fn codex_package_stamps(executable: &Path) -> Vec<(PathBuf, Option<CodexExecutableStamp>)> {
    let Some(directory) = executable.parent() else {
        return Vec::new();
    };
    // npm's .cmd/JS wrapper can remain unchanged when its package is replaced.
    // Stamp both present and absent conventional manifests so installing or
    // removing the package at the same wrapper path invalidates the profile.
    let mut manifests = vec![directory.join("node_modules/@openai/codex/package.json")];
    if let Some(parent) = directory.parent() {
        manifests.push(parent.join("lib/node_modules/@openai/codex/package.json"));
    }
    // POSIX npm shims canonicalize into @openai/codex/bin/codex.js. Native
    // platform packages can live a few levels below @openai/codex-<target>.
    // Inspect only bounded conventional ancestors, never a recursive scan.
    for ancestor in directory.ancestors().take(6) {
        let package_name = ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let scope = ancestor
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str());
        if scope == Some("@openai")
            && (package_name == "codex" || package_name.starts_with("codex-"))
        {
            let manifest = ancestor.join("package.json");
            if !manifests.contains(&manifest) {
                manifests.push(manifest);
            }
        }
    }
    manifests
        .into_iter()
        .map(|path| {
            let stamp = codex_executable_stamp(&path);
            (path, stamp)
        })
        .collect()
}

fn codex_consumer_context_from_inputs(
    explicit: Option<PathBuf>,
    declared: Option<DeclaredCodexRuntime>,
    discover: impl FnOnce() -> Option<PathBuf>,
    home: PathBuf,
    codex_home: PathBuf,
) -> CodexConsumerContext {
    let explicitly_declared = explicit.is_some() || declared.is_some();
    let requested = explicit
        .as_ref()
        .or_else(|| declared.as_ref().map(|hint| &hint.executable));
    let executable = match requested {
        Some(path) => resolve_codex_cli_candidate(path, true),
        None => discover(),
    };
    let key = executable.and_then(|executable| {
        let declared_desktop_version = declared.and_then(|hint| {
            let declared_executable = resolve_codex_cli_candidate(&hint.executable, true)?;
            codex_executable_paths_match(&executable, &declared_executable)
                .then_some(hint.desktop_version)
                .flatten()
        });
        Some(CodexConsumerKey {
            executable_stamp: codex_executable_stamp(&executable)?,
            package_stamps: codex_package_stamps(&executable),
            executable,
            home,
            codex_home,
            environment_codex_home: None,
            declared_desktop_version,
        })
    });
    CodexConsumerContext {
        key,
        explicitly_declared,
    }
}

fn codex_consumer_context(config_text: &str) -> CodexConsumerContext {
    current_codex_consumer_context(declared_codex_runtime(config_text))
}

fn current_codex_consumer_context(declared: Option<DeclaredCodexRuntime>) -> CodexConsumerContext {
    current_codex_consumer_context_for_dir(declared, get_codex_config_dir())
}

fn current_codex_consumer_context_for_dir(
    declared: Option<DeclaredCodexRuntime>,
    codex_home: PathBuf,
) -> CodexConsumerContext {
    let explicit = std::env::var_os("CODEX_CLI_PATH").map(PathBuf::from);
    let discover = || {
        // The fixed candidates already lead the discovery list. Check them
        // first so an ordinary PATH installation does not enumerate fallback
        // version-manager directories for every routing revision read.
        let executable = CODEX_CLI_FIXED_CANDIDATES
            .iter()
            .find_map(|candidate| resolve_codex_cli_candidate(Path::new(candidate), false))
            .or_else(|| {
                discovered_codex_cli_candidates()
                    .iter()
                    .find_map(|candidate| resolve_codex_cli_candidate(candidate, false))
            });
        #[cfg(all(windows, not(test)))]
        let executable = executable.or_else(discover_windows_store_codex_cli);
        executable
    };
    let mut consumer = codex_consumer_context_from_inputs(
        explicit,
        declared,
        discover,
        get_home_dir(),
        codex_home,
    );
    if let Some(key) = consumer.key.as_mut() {
        // The CLI inherits this independently of CC Switch's target directory.
        key.environment_codex_home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    }
    consumer
}

fn current_codex_runtime_declaration(path: &Path) -> Option<Option<DeclaredCodexRuntime>> {
    let revision = FileRevision::read_optional(path)?;
    let mut cache = CODEX_RUNTIME_DECLARATION_CACHE.lock().ok()?;
    if let Some((cached_path, cached_revision, declared)) = cache.as_ref() {
        if cached_path == path && *cached_revision == revision {
            return Some(declared.clone());
        }
    }
    let declared = match revision {
        Some(_) => declared_codex_runtime(&fs::read_to_string(path).ok()?),
        None => None,
    };
    if FileRevision::read_optional(path)? != revision {
        return None;
    }
    *cache = Some((path.to_owned(), revision, declared.clone()));
    Some(declared)
}

fn get_or_load_codex_consumer_profile<F>(
    cache: &Mutex<Option<CachedCodexConsumerProfile>>,
    key: &CodexConsumerKey,
    now: std::time::Instant,
    loader: F,
) -> Result<Option<Vec<Value>>, AppError>
where
    F: FnOnce() -> Result<Option<Vec<Value>>, AppError>,
{
    let mut entry = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = entry.as_ref().filter(|cached| cached.is_current(key, now)) {
        return Ok(cached.bundled_models.clone());
    }
    let bundled_models = loader()?.filter(|models| !models.is_empty());
    *entry = Some(CachedCodexConsumerProfile {
        key: key.clone(),
        bundled_models: bundled_models.clone(),
        attempted_at: now,
    });
    Ok(bundled_models)
}

fn load_codex_consumer_profile_with<F>(
    consumer: &CodexConsumerContext,
    cache: &Mutex<Option<CachedCodexConsumerProfile>>,
    now: std::time::Instant,
    loader: F,
) -> Result<Option<Vec<Value>>, AppError>
where
    F: FnOnce(&Path) -> Result<Option<Vec<Value>>, AppError>,
{
    let Some(key) = consumer.key.as_ref() else {
        return Ok(None);
    };
    get_or_load_codex_consumer_profile(cache, key, now, || loader(&key.executable))
}

fn codex_bundled_models_command(candidate: &Path) -> Command {
    let mut command = Command::new(candidate);
    command
        .args(["debug", "models", "--bundled"])
        .stdin(Stdio::null());

    // A release build uses the Windows GUI subsystem, so a console child that
    // is created without this flag gets its own transient console window. npm
    // installs Codex as `codex.cmd`, which Windows launches through cmd.exe.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
}

#[cfg(not(test))]
fn load_codex_bundled_models_uncached(executable: &Path) -> Option<Vec<Value>> {
    // Probe exactly the selected consumer. A failed/old explicit runtime must
    // never silently borrow metadata from another installed Codex binary.
    let output = crate::codex_desktop::command_output_with_timeout(
        &mut codex_bundled_models_command(executable),
        std::time::Duration::from_secs(5),
    )?;
    if !output.status.success() {
        // Do not log arbitrary subprocess stderr: wrappers may print secrets.
        log::debug!("Selected Codex runtime did not return bundled model metadata");
        return None;
    }
    let catalog: Value = serde_json::from_slice(&output.stdout).ok()?;
    catalog
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .filter(|models| codex_consumer_model_template(models).is_some())
}

fn load_codex_bundled_models_for_consumer(consumer: &CodexConsumerContext) -> Option<Vec<Value>> {
    #[cfg(test)]
    {
        // Tests inject profiles below, never execute a machine's CLI.
        let _ = consumer;
        None
    }
    #[cfg(not(test))]
    {
        load_codex_consumer_profile_with(
            consumer,
            &CODEX_CONSUMER_PROFILE_CACHE,
            std::time::Instant::now(),
            |executable| Ok(load_codex_bundled_models_uncached(executable)),
        )
        .ok()
        .flatten()
    }
}

fn load_codex_bundled_models_at(codex_home: &Path) -> Option<Vec<Value>> {
    #[cfg(test)]
    {
        let _ = codex_home;
        None
    }
    #[cfg(not(test))]
    {
        let path = codex_home.join("config.toml");
        let declared = current_codex_runtime_declaration(&path).unwrap_or_else(|| {
            fs::read_to_string(&path)
                .ok()
                .and_then(|config| declared_codex_runtime(&config))
        });
        load_codex_bundled_models_for_consumer(&current_codex_consumer_context_for_dir(
            declared,
            codex_home.to_owned(),
        ))
    }
}

fn codex_consumer_model_template(models: &[Value]) -> Option<Value> {
    // Old runtimes may not ship the current preferred slug. Their own native
    // ModelInfo still provides a safer parser shape than a newer static model.
    let usable = |model: &&Value| model.is_object() && codex_catalog_has_instruction_source(model);
    models
        .iter()
        .filter(usable)
        .find(|model| {
            model.get("slug").and_then(Value::as_str) == Some(CODEX_MODEL_CATALOG_TEMPLATE_SLUG)
        })
        .or_else(|| models.iter().find(usable))
        .cloned()
}

fn load_codex_model_template_static() -> Option<Value> {
    let text = include_str!("resources/gpt5_5_template.json");
    match serde_json::from_str(text) {
        Ok(template) => Some(template),
        Err(e) => {
            log::warn!("Failed to parse bundled gpt-5.5 template: {e}");
            None
        }
    }
}

fn load_codex_native_responses_template() -> Value {
    let text = include_str!("resources/codex_native_responses_template.json");
    serde_json::from_str(text).unwrap_or_else(|e| {
        log::warn!("Failed to parse bundled native Responses Codex template: {e}");
        json!({
            "slug": CODEX_MODEL_CATALOG_TEMPLATE_SLUG,
            "display_name": CODEX_MODEL_CATALOG_TEMPLATE_SLUG,
            "base_instructions": "You are Codex, a coding agent.",
            "shell_type": "shell_command"
        })
    })
}

/// Bundled copy of DeepSeek's official Codex models.json — the exact file
/// their one-click integration script writes (api-docs.deepseek.com →
/// quick_start/agent_integrations/codex): freeform apply_patch, GPT-5 harness
/// base_instructions, low/high/max reasoning levels, web_search supported,
/// 1m context. Declares `minimal_client_version` 0.144.0.
fn load_codex_deepseek_official_catalog_models() -> Vec<Value> {
    let text = include_str!("resources/codex_deepseek_catalog_template.json");
    let catalog: Value =
        serde_json::from_str(text).expect("bundled DeepSeek official catalog must be valid JSON");
    catalog
        .get("models")
        .and_then(|models| models.as_array())
        .cloned()
        .unwrap_or_default()
}

/// Official vendor catalog entries for the provider in `config_text`, if its
/// gateway ships one. Only the `NativeResponses` profile qualifies: ProxyChat
/// runs through cc-switch's converter (gpt-5.5 template contract) and the
/// Anthropic transform drops custom tools. The exact DeepSeek endpoint owns
/// the vendor harness and freeform tools.
fn codex_official_vendor_catalog_models(
    config_text: &str,
    profile: CodexCatalogToolProfile,
) -> Option<Vec<Value>> {
    if profile != CodexCatalogToolProfile::NativeResponses {
        return None;
    }
    use crate::reasoning_capabilities::provider_metadata::detect_platform_from_settings;
    if detect_platform_from_settings(&json!({"config": config_text})) == Some("deepseek") {
        let models = load_codex_deepseek_official_catalog_models();
        if !models.is_empty() {
            return Some(models);
        }
    }
    None
}

/// Build one catalog entry from an official vendor catalog: match the user's
/// model id against the vendor entries by slug; an unknown id clones the
/// vendor's first (flagship) entry so it keeps the gateway's capability
/// profile without impersonating the flagship. The official entry is
/// authoritative — no tool-profile stripping — but explicit per-row user
/// overrides still win.
fn codex_vendor_catalog_model_entry(
    vendor_models: &[Value],
    spec: &CodexCatalogModelSpec,
    priority: usize,
) -> Value {
    let matched = vendor_models.iter().find(|entry| {
        entry
            .get("slug")
            .and_then(|slug| slug.as_str())
            .is_some_and(|slug| slug.eq_ignore_ascii_case(&spec.model))
    });
    let mut entry = match matched {
        Some(found) => found.clone(),
        None => vendor_models.first().cloned().unwrap_or_else(|| json!({})),
    };
    let Some(entry_obj) = entry.as_object_mut() else {
        return json!({});
    };

    if matched.is_none() {
        let display_name = if spec.display_name.trim().is_empty() {
            &spec.model
        } else {
            &spec.display_name
        };
        entry_obj.insert("slug".to_string(), json!(spec.model));
        entry_obj.insert("display_name".to_string(), json!(display_name));
        entry_obj.insert("description".to_string(), json!(display_name));
        entry_obj.insert("priority".to_string(), json!(1000 + priority));
        let input_modalities = if spec.text_only {
            vec!["text".to_string()]
        } else {
            codex_catalog_input_modalities(&spec.model, spec.input_modalities.as_deref())
        };
        entry_obj.insert("input_modalities".to_string(), json!(input_modalities));
    }

    // Explicit user overrides win over the official entry; absent values keep
    // the vendor's declarations (context window, modalities, harness, ...).
    if !spec.display_name.trim().is_empty() {
        let display_name = &spec.display_name;
        entry_obj.insert("display_name".to_string(), json!(display_name));
    }
    entry_obj.insert("context_window".to_string(), json!(spec.context_window));
    entry_obj.insert("max_context_window".to_string(), json!(spec.context_window));
    if let Some(parallel) = spec.supports_parallel_tool_calls {
        entry_obj.insert("supports_parallel_tool_calls".to_string(), json!(parallel));
    }
    if let Some(modalities) = spec.input_modalities.as_deref() {
        entry_obj.insert("input_modalities".to_string(), json!(modalities));
    }
    if let Some(base_instructions) = spec
        .base_instructions
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        entry_obj.insert("base_instructions".to_string(), json!(base_instructions));
    }
    apply_codex_model_reasoning_capability(entry_obj, spec.reasoning.as_ref());
    project_codex_desktop_model_fields(entry_obj, spec);

    // Defensive: if a future codex parser requires a field the vendor file
    // predates, backfill only whitelisted parser-required keys.
    fill_template_fields_from_static(&mut entry);
    entry
}

/// Fields Codex's external-catalog parser REQUIRES (no serde default): when
/// one is missing Codex rejects the whole catalog file at startup ("missing
/// field ..."). `supports_parallel_tool_calls` is required by the Codex
/// 0.148-era Desktop parser but ignored as an unknown field by newer serde
/// models after the capability was retired. Backfilling an explicit `false`
/// compatibility default therefore keeps old clients parseable without claiming an
/// unverified parallel-call capability. Instructions have an either/or
/// contract: retain `base_instructions` or `model_messages.instructions_template`.
/// The backfill below checks this separately so valid message-only templates
/// do not gain a competing instruction source.
/// When Codex requires a new field, add it here AND to the static templates.
const CODEX_CATALOG_PARSER_REQUIRED_FIELDS: &[&str] = &[
    "supports_reasoning_summaries",
    "supports_parallel_tool_calls",
];

/// `models_cache.json` is shared by every Codex install on the machine (npm
/// CLI, desktop-bundled binary, ...), and each version serializes its own
/// `ModelInfo` shape — the cache's field set follows whichever process wrote
/// it last, so it cannot be assumed to satisfy the current external-catalog
/// schema (observed live: 0.144.5 requires `supports_reasoning_summaries`
/// while a coexisting build kept rewriting the cache without it). Backfill
/// ONLY parser-required fields from the bundled static template: optional
/// capability fields keep their missing-means-default semantics, and existing
/// valid instruction sources always win.
fn fill_template_fields_from_static(template: &mut Value) {
    let Some(static_template) = load_codex_model_template_static() else {
        return;
    };
    let (Some(template_obj), Some(static_obj)) =
        (template.as_object_mut(), static_template.as_object())
    else {
        return;
    };
    for key in CODEX_CATALOG_PARSER_REQUIRED_FIELDS {
        if !template_obj.contains_key(*key) {
            if *key == "supports_parallel_tool_calls" {
                template_obj.insert((*key).to_string(), Value::Bool(false));
                continue;
            }
            if let Some(value) = static_obj.get(*key) {
                template_obj.insert((*key).to_string(), value.clone());
            }
        }
    }
    if !codex_catalog_has_instruction_source(template)
        && static_obj
            .get("base_instructions")
            .is_some_and(Value::is_string)
    {
        template["base_instructions"] = static_obj["base_instructions"].clone();
    }
}

fn codex_catalog_has_instruction_source(model: &Value) -> bool {
    model.get("base_instructions").is_some_and(Value::is_string)
        || model
            .pointer("/model_messages/instructions_template")
            .is_some_and(Value::is_string)
}

fn backfill_codex_cache_instruction_sources(cache: &mut Value) -> bool {
    let Some(models) = cache.get_mut("models").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for model in models {
        if !codex_catalog_has_instruction_source(model) {
            fill_template_fields_from_static(model);
            changed |= codex_catalog_has_instruction_source(model);
        }
    }
    changed
}

fn preferred_codex_model_template<F>(
    cached: Option<Value>,
    bundled: F,
) -> Result<Option<Value>, AppError>
where
    F: FnOnce() -> Result<Option<Value>, AppError>,
{
    Ok(bundled()?.or(cached))
}

fn codex_consumer_allows_shared_cache_template(consumer: &CodexConsumerContext) -> bool {
    // models_cache.json is shared by terminal/desktop installations and may be
    // CC Switch's own projection. client_version alone proves neither its
    // author nor parser shape. Use it only for the legacy, unknown-consumer case.
    consumer.key.is_none() && !consumer.explicitly_declared
}

fn assemble_codex_model_catalog_template(
    cached: Option<Value>,
    bundled: Option<Value>,
) -> Result<Value, AppError> {
    if let Some(mut template) = preferred_codex_model_template(cached, || Ok(bundled))? {
        fill_template_fields_from_static(&mut template);
        return Ok(template);
    }
    // This fallback is best-effort compatibility, not evidence that a selected
    // runtime supports every field or a reason to demand the latest CLI.
    load_codex_model_template_static().ok_or_else(|| {
        AppError::Message(format!(
            "Codex model catalog template `{CODEX_MODEL_CATALOG_TEMPLATE_SLUG}` not found."
        ))
    })
}

fn load_codex_model_catalog_template(config_text: &str) -> Result<Value, AppError> {
    #[cfg(test)]
    let consumer = CodexConsumerContext {
        key: None,
        explicitly_declared: false,
    };
    #[cfg(not(test))]
    let consumer = codex_consumer_context(config_text);
    #[cfg(test)]
    let _ = config_text;
    let bundled = load_codex_bundled_models_for_consumer(&consumer)
        .as_deref()
        .and_then(codex_consumer_model_template);
    let cached = if codex_consumer_allows_shared_cache_template(&consumer) {
        load_codex_model_template_from_cache()?
    } else {
        None
    };
    // Do not cache assembled/static templates: shared sources, HOME, and the
    // selected runtime can change, including recovery after a failed probe.
    assemble_codex_model_catalog_template(cached, bundled)
}

fn codex_model_catalog_from_specs(
    specs: &[CodexCatalogModelSpec],
    template: &Value,
    profile: CodexCatalogToolProfile,
    default_context_window: u64,
) -> Value {
    let entries: Vec<Value> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            codex_catalog_model_entry(template, spec, index, profile, default_context_window)
        })
        .collect();

    json!({ "models": entries })
}

/// 生成 provider inline `models` 使用的 reasoning effort 数组。
///
/// Codex Desktop 的不同读取路径对 TOML provider model 的字段兼容度不同；
/// 因此 inline model 同时写 snake_case 和 camelCase 两组字段，后续 app-server
/// 无论是按 config schema 解析还是直接转成前端对象，都能保留 reasoning 菜单。
fn codex_provider_reasoning_efforts_toml_array(levels: &[Value], key: &str) -> toml_edit::Value {
    let mut array = Array::default();
    for level in levels {
        if let Some(effort) = codex_reasoning_effort_name(level) {
            let mut entry = InlineTable::new();
            entry.insert(key, effort.into());
            entry.insert(
                "description",
                codex_reasoning_level_description(level, effort).into(),
            );
            array.push(toml_edit::Value::InlineTable(entry));
        }
    }
    toml_edit::Value::Array(array)
}

/// 把 catalog 中的字符串数组投影到 provider inline model。
fn codex_provider_string_toml_array(value: Option<&Value>) -> Option<toml_edit::Value> {
    let values = value?.as_array()?;
    let mut array = Array::default();
    for value in values {
        let value = value.as_str()?.trim();
        if !value.is_empty() {
            array.push(value);
        }
    }
    Some(toml_edit::Value::Array(array))
}

/// 把官方 service tier 对象数组无损投影到 provider inline model。
///
/// Codex 当前字段均为标量；遇到未来新增的复合字段时返回 None，让 JSON catalog
/// 继续作为权威来源，避免生成一个结构错误的 TOML 条目。
fn codex_provider_service_tiers_toml_array(value: Option<&Value>) -> Option<toml_edit::Value> {
    let tiers = value?.as_array()?;
    let mut array = Array::default();
    for tier in tiers {
        let tier = tier.as_object()?;
        let mut inline = InlineTable::new();
        for (field, value) in tier {
            let value = match value {
                Value::String(value) => value.as_str().into(),
                Value::Bool(value) => (*value).into(),
                Value::Number(value) if value.is_i64() => value.as_i64()?.into(),
                Value::Number(value) if value.is_f64() => value.as_f64()?.into(),
                Value::Null => continue,
                _ => return None,
            };
            inline.insert(field, value);
        }
        array.push(toml_edit::Value::InlineTable(inline));
    }
    Some(toml_edit::Value::Array(array))
}

#[cfg(test)]
fn codex_model_catalog_from_settings(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
) -> Result<Option<Value>, AppError> {
    let specs = codex_catalog_model_specs(settings, config_text);
    render_codex_model_catalog(&specs, config_text, profile)
}

fn render_codex_model_catalog(
    specs: &[CodexCatalogModelSpec],
    config_text: &str,
    profile: CodexCatalogToolProfile,
) -> Result<Option<Value>, AppError> {
    if specs.is_empty() {
        return Ok(None);
    }

    // Vendors that publish an OFFICIAL Codex models.json for their native
    // `/responses` gateway get it mirrored verbatim instead of the neutral
    // template: its freeform apply_patch, vendor harness base_instructions and
    // reasoning levels are load-bearing (the harness tells the model to use
    // apply_patch, so catalog and harness must stay consistent).
    if let Some(vendor_models) = codex_official_vendor_catalog_models(config_text, profile) {
        let entries: Vec<Value> = specs
            .iter()
            .enumerate()
            .map(|(index, spec)| codex_vendor_catalog_model_entry(&vendor_models, spec, index))
            .collect();
        return Ok(Some(json!({ "models": entries })));
    }

    let default_context_window =
        extract_codex_top_level_u64(config_text, "model_context_window").unwrap_or(128_000);

    // Native providers use the bundled clean template (no freeform apply_patch,
    // no cache dependency); proxy-chat providers keep cloning Codex's gpt-5.5
    // entry so the proxy can rewrite custom<->function tools as before.
    let template = match profile {
        CodexCatalogToolProfile::NativeResponses | CodexCatalogToolProfile::Anthropic => {
            load_codex_native_responses_template()
        }
        CodexCatalogToolProfile::ProxyChat => load_codex_model_catalog_template(config_text)?,
    };
    Ok(Some(codex_model_catalog_from_specs(
        specs,
        &template,
        profile,
        default_context_window,
    )))
}

/// 为当前活动 custom provider 生成 Codex Desktop 可枚举的内联模型数组。
fn codex_provider_models_toml_array(
    specs: &[CodexCatalogModelSpec],
    catalog: Option<&Value>,
) -> Item {
    let mut array = Array::default();
    for spec in specs {
        let model_id = spec.model.to_ascii_lowercase();
        let catalog_entry = catalog
            .and_then(|catalog| catalog.get("models"))
            .and_then(Value::as_array)
            .and_then(|models| {
                models.iter().find(|model| {
                    codex_model_stable_id(model).as_deref() == Some(model_id.as_str())
                })
            });
        let display_name = catalog_entry
            .and_then(|entry| {
                entry
                    .get("display_name")
                    .or_else(|| entry.get("displayName"))
            })
            .and_then(Value::as_str)
            .unwrap_or(&spec.display_name);
        let picker_model = catalog_entry.and_then(Value::as_object);
        let default_reasoning_effort = picker_model.and_then(codex_picker_default_reasoning_effort);
        let supported_reasoning_levels = picker_model.and_then(codex_picker_reasoning_levels);
        let mut model = InlineTable::new();
        model.insert("model", spec.model.as_str().into());
        model.insert("slug", spec.model.as_str().into());
        model.insert("id", spec.model.as_str().into());
        if let Some(upstream_model) = &spec.upstream_model {
            model.insert("upstreamModel", upstream_model.as_str().into());
            model.insert("upstream_model", upstream_model.as_str().into());
        }
        model.insert("display_name", display_name.into());
        model.insert("displayName", display_name.into());
        model.insert("description", display_name.into());
        model.insert(
            "context_window",
            i64::try_from(spec.context_window)
                .unwrap_or(i64::MAX)
                .into(),
        );
        model.insert(
            "contextWindow",
            i64::try_from(spec.context_window)
                .unwrap_or(i64::MAX)
                .into(),
        );
        if let Some(default_reasoning_effort) = default_reasoning_effort {
            model.insert("default_reasoning_effort", default_reasoning_effort.into());
            model.insert("default_reasoning_level", default_reasoning_effort.into());
            model.insert("defaultReasoningEffort", default_reasoning_effort.into());
        }
        if let Some(levels) = supported_reasoning_levels {
            for (field, entry_field) in CODEX_PICKER_REASONING_LEVEL_FIELDS[..3]
                .iter()
                .zip(CODEX_PICKER_REASONING_ENTRY_FIELDS)
            {
                model.insert(
                    *field,
                    codex_provider_reasoning_efforts_toml_array(levels, entry_field),
                );
            }
        }
        if let Some(entry) = catalog_entry {
            for fields in REASONING_SUMMARY_PICKER_FIELDS {
                if let Some(value) = declared_reasoning_summary_field(entry, fields) {
                    for field in fields {
                        model.insert(field, value.into());
                    }
                }
            }
        }
        // Mirror the generated canonical projection for Desktop's inline
        // fallback too; do not reclassify capabilities or retain stale data.
        if let Some((kind, disable_allowed, fingerprint)) = catalog_entry
            .and_then(|entry| entry.get("ccSwitchReasoningControl"))
            .and_then(|control| {
                Some((
                    control.get("kind")?.as_str()?,
                    control.get("disableAllowed")?.as_bool()?,
                    control.get("fingerprint")?.as_str()?,
                ))
            })
            .filter(|(kind, _, fingerprint)| *kind == "boolean" && !fingerprint.trim().is_empty())
        {
            let mut control = InlineTable::new();
            control.insert("kind", kind.into());
            control.insert("disableAllowed", disable_allowed.into());
            control.insert("fingerprint", fingerprint.into());
            model.insert("ccSwitchReasoningControl", control.into());
        }
        if let Some(speed_tiers) = codex_provider_string_toml_array(
            catalog_entry.and_then(|entry| entry.get("additional_speed_tiers")),
        ) {
            model.insert("additional_speed_tiers", speed_tiers.clone());
            model.insert("additionalSpeedTiers", speed_tiers);
        }
        if let Some(service_tiers) = codex_provider_service_tiers_toml_array(
            catalog_entry.and_then(|entry| entry.get("service_tiers")),
        ) {
            model.insert("service_tiers", service_tiers.clone());
            model.insert("serviceTiers", service_tiers);
        }
        if let Some(default_service_tier) = catalog_entry
            .and_then(|entry| entry.get("default_service_tier"))
            .and_then(Value::as_str)
        {
            model.insert("default_service_tier", default_service_tier.into());
            model.insert("defaultServiceTier", default_service_tier.into());
        }
        if let Some(input_modalities) =
            codex_provider_string_toml_array(catalog_entry.and_then(|entry| {
                entry
                    .get("input_modalities")
                    .or_else(|| entry.get("inputModalities"))
            }))
        {
            model.insert("input_modalities", input_modalities.clone());
            model.insert("inputModalities", input_modalities);
        }
        if let Some(parallel) = catalog_entry
            .and_then(|entry| {
                entry
                    .get("supports_parallel_tool_calls")
                    .or_else(|| entry.get("supportsParallelToolCalls"))
            })
            .and_then(Value::as_bool)
        {
            model.insert("supports_parallel_tool_calls", parallel.into());
            model.insert("supportsParallelToolCalls", parallel.into());
        }
        if let Some(multi_agent_version) = catalog_entry
            .and_then(|entry| {
                entry
                    .get("multi_agent_version")
                    .or_else(|| entry.get("multiAgentVersion"))
            })
            .and_then(Value::as_str)
        {
            model.insert("multi_agent_version", multi_agent_version.into());
            model.insert("multiAgentVersion", multi_agent_version.into());
        }
        if let Some(supports_personality) = catalog_entry
            .and_then(|entry| {
                entry
                    .get("supports_personality")
                    .or_else(|| entry.get("supportsPersonality"))
            })
            .and_then(Value::as_bool)
        {
            model.insert("supports_personality", supports_personality.into());
            model.insert("supportsPersonality", supports_personality.into());
        }
        if let Some(model_specialty) = catalog_entry
            .and_then(|entry| {
                entry
                    .get("model_specialty")
                    .or_else(|| entry.get("modelSpecialty"))
            })
            .and_then(Value::as_str)
        {
            model.insert("model_specialty", model_specialty.into());
            model.insert("modelSpecialty", model_specialty.into());
        }
        model.insert("visibility", "list".into());
        model.insert("show_in_picker", true.into());
        model.insert("supported_in_api", true.into());
        model.insert("hidden", false.into());
        model.insert("isDefault", spec.is_default.into());
        array.push(toml_edit::Value::InlineTable(model));
    }
    Item::Value(toml_edit::Value::Array(array))
}

/// 将模型目录同步到活动 provider 的 `models` 字段。
///
/// Codex Desktop 的 app-server 会把 custom provider 标为“自定义”，但候选菜单仍需要
/// provider 内部能枚举模型；只写顶层 `model_catalog_json` 对部分 Desktop 版本不够。
fn set_active_codex_provider_models(
    doc: &mut DocumentMut,
    specs: &[CodexCatalogModelSpec],
    catalog: Option<&Value>,
) {
    let Some(provider_id) = active_codex_model_provider_id(doc) else {
        return;
    };
    if !is_custom_codex_model_provider_id(&provider_id) {
        return;
    }

    let Some(model_providers) = doc
        .entry("model_providers")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
    else {
        return;
    };
    if !model_providers.contains_key(&provider_id) {
        model_providers.insert(&provider_id, toml_edit::table());
    }
    if let Some(provider_table) = model_providers
        .get_mut(provider_id.as_str())
        .and_then(Item::as_table_like_mut)
    {
        provider_table.insert("models", codex_provider_models_toml_array(specs, catalog));
    }
}

/// 移除当前活动 custom provider 下由 CCSwitch catalog 投影出的模型数组。
fn remove_active_codex_provider_models(doc: &mut DocumentMut) {
    let Some(provider_id) = active_codex_model_provider_id(doc) else {
        return;
    };
    if !is_custom_codex_model_provider_id(&provider_id) {
        return;
    }
    if let Some(provider_table) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|table| table.get_mut(provider_id.as_str()))
        .and_then(Item::as_table_like_mut)
    {
        provider_table.remove("models");
    }
}

/// A generated history alias can inherit the Router's old private model list
/// when auth planning clones its table before catalog projection runs.
/// Return whether it drifted so readback can reject an old Ready receipt.
fn managed_codex_history_alias_has_models(doc: &DocumentMut) -> bool {
    doc.get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
        .is_some_and(|alias| {
            codex_provider_table_has_custom_history_alias_marker(alias)
                && alias
                    .as_table_like()
                    .is_some_and(|table| table.get("models").is_some())
        })
}

fn remove_managed_codex_history_alias_models(doc: &mut DocumentMut) -> bool {
    let Some(alias) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.get_mut(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
    else {
        return false;
    };
    codex_provider_table_has_custom_history_alias_marker(alias)
        && alias
            .as_table_like_mut()
            .is_some_and(|table| table.remove("models").is_some())
}

#[cfg(test)]
fn set_codex_model_catalog_json_field(
    config_text: &str,
    catalog_path: Option<&Path>,
) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    match catalog_path {
        Some(path) => {
            doc["model_catalog_json"] = toml_edit::value(path.to_string_lossy().as_ref());
        }
        None => {
            let should_remove = doc
                .get("model_catalog_json")
                .and_then(|item| item.as_str())
                .map(codex_model_catalog_path_is_cc_switch_owned)
                .unwrap_or(false);
            if should_remove {
                doc.as_table_mut().remove("model_catalog_json");
            }
        }
    }

    Ok(doc.to_string())
}

/// Codex Desktop 严格配置诊断生效的最小版本。
///
/// openai/codex PR #44691（2026-09-11 合入）让 Desktop 捆绑的 runtime 对未识别的
/// 配置键启用严格诊断；`[model_providers.<id>].models` 是 CCSwitch 私有内联投影，
/// 正是触发 "unrecognized configuration settings" 警告的键之一。Desktop 按每日一
/// 列车发布，26.912（09-12 构建）是首个必然捆绑包含该 PR 的 runtime 的车，因此以
/// Desktop 包版本作为门控信号。
const CODEX_DESKTOP_STRICT_CONFIG_MIN_VERSION: [u32; 3] = [26, 912, 0];

/// 版本逐位比较，缺位按 0 补齐。
fn desktop_version_is_at_least(version: &[u32], minimum: [u32; 3]) -> bool {
    (0..minimum.len())
        .map(|index| version.get(index).copied().unwrap_or(0))
        .cmp(minimum)
        .is_ge()
}

/// The private provider `models` field is only for a declared, matching legacy
/// Desktop runtime. All other consumers get the documented catalog pointer.
fn projection_write_inline_provider_models_for(version: Option<&[u32]>) -> bool {
    version.is_some_and(|version| {
        is_codex_desktop_version(version)
            && !desktop_version_is_at_least(version, CODEX_DESKTOP_STRICT_CONFIG_MIN_VERSION)
    })
}

/// 官方模型目录刷新的单次时间预算：只用于后台调度，任何调用者都不等待它。
#[cfg(not(test))]
const CODEX_PUBLIC_CATALOG_REFRESH_BUDGET_SECS: u64 = 20;

/// 后台调度官方模型目录刷新；立即返回，不联网、不阻塞。
///
/// 这个函数从同步投影路径调用，调用方可能正持有接管锁，因此这里只做一次
/// 去重调度：真正的抓取在后台任务里进行，失败继续使用已有快照。六小时 TTL 与
/// 失败冷却都在 `refresh_public_official_catalog_if_needed` 内部判定。
fn schedule_codex_public_official_catalog_refresh() {
    #[cfg(test)]
    {
        // 单元测试不发起网络请求：测试运行时无法推进定时器，等待网络会挂死。
        return;
    }
    #[cfg(not(test))]
    {
        if !codex_public_official_models_cache_needs_refresh() {
            return;
        }
        tauri::async_runtime::spawn(async {
            let refresh =
                crate::services::codex_oauth_models::refresh_public_official_catalog_if_needed();
            match tokio::time::timeout(
                std::time::Duration::from_secs(CODEX_PUBLIC_CATALOG_REFRESH_BUDGET_SECS),
                refresh,
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => log::warn!(
                    "using stale Codex official model catalog after refresh failure: {error}"
                ),
                Err(_) => log::warn!(
                    "Codex official model catalog refresh exceeded its {}s budget",
                    CODEX_PUBLIC_CATALOG_REFRESH_BUDGET_SECS
                ),
            }
        });
    }
}

/// 在接管锁之外预热当前 consumer 的 bundled 模型，并调度官方目录刷新。
pub(crate) async fn prewarm_codex_projection_processes() {
    #[cfg(not(test))]
    {
        schedule_codex_public_official_catalog_refresh();
        let detection = tauri::async_runtime::spawn_blocking(|| {
            load_codex_bundled_models_at(&get_codex_config_dir())
        });
        match tokio::time::timeout(std::time::Duration::from_secs(8), detection).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => log::warn!("Codex bundled 模型探测任务失败: {error}"),
            Err(_) => log::warn!("Codex bundled 模型探测超时，使用已有目录和静态模板"),
        }
    }
}

/// Read compatibility from the same declared runtime/config snapshot being
/// projected, never the highest unrelated installed Desktop version. No process
/// detection is permitted in this write-path lookup. The paired app version is
/// a declared runtime hint, not proof of all concurrently running consumers.
fn codex_desktop_version_for_consumer(consumer: &CodexConsumerContext) -> Option<Vec<u32>> {
    consumer.key.as_ref()?.declared_desktop_version.clone()
}

fn codex_desktop_version_for_projection(config_text: &str) -> Option<Vec<u32>> {
    codex_desktop_version_for_consumer(&codex_consumer_context(config_text))
}

/// Never infer legacy inline-model support from discovery, CLI help, or
/// fallback/static catalogs. Use the paired declaration for this snapshot.
fn projection_write_inline_provider_models(config_text: &str) -> bool {
    projection_write_inline_provider_models_for(
        codex_desktop_version_for_projection(config_text).as_deref(),
    )
}

/// 同步 Codex Desktop 需要的 catalog 指针和 provider 内联模型。
fn set_codex_model_catalog_projection_fields(
    config_text: &str,
    catalog_path: Option<&Path>,
    specs: Option<&[CodexCatalogModelSpec]>,
    catalog: Option<&Value>,
    write_inline_provider_models: bool,
) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    match (catalog_path, specs) {
        (Some(path), Some(specs)) => {
            let revision = catalog
                .and_then(|catalog| catalog.get(CODEX_CATALOG_REVISION_FIELD))
                .and_then(Value::as_str);
            let empty_native_catalog = catalog
                .and_then(|catalog| catalog.get("models"))
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            // Keep the canonical artifact/cache paired with this exact config
            // revision. An existing external pointer remains user-owned.
            let existing_pointer_is_external = doc
                .get("model_catalog_json")
                .and_then(Item::as_str)
                .is_some_and(|pointer| !codex_model_catalog_path_is_cc_switch_owned(pointer));
            let mut pointer = toml_edit::Value::from(path.to_string_lossy().as_ref());
            if let Some(revision) = revision {
                pointer
                    .decor_mut()
                    .set_suffix(format!(" {CODEX_CATALOG_REVISION_COMMENT} {revision}"));
            }
            // Recent Codex clients reject an empty native catalog payload. For
            // a canonical empty inventory, omit a CCSwitch-owned pointer and
            // carry the catalog revision in a standalone marker instead. A
            // user-owned external pointer remains untouched while the marker
            // keeps the canonical empty catalog authoritative to CCSwitch.
            let updated = if empty_native_catalog {
                if !existing_pointer_is_external {
                    doc.as_table_mut().remove("model_catalog_json");
                }
                replace_codex_empty_catalog_revision_marker(&doc.to_string(), revision)
            } else {
                doc["model_catalog_json"] = Item::Value(pointer);
                replace_codex_empty_catalog_revision_marker(&doc.to_string(), None)
            };
            doc.clone_from(&updated.parse::<DocumentMut>().map_err(|e| {
                AppError::Message(format!(
                    "Invalid Codex config.toml after catalog marker cleanup: {e}"
                ))
            })?);
            if write_inline_provider_models {
                set_active_codex_provider_models(&mut doc, specs, catalog);
            } else {
                remove_active_codex_provider_models(&mut doc);
                remove_managed_codex_history_alias_models(&mut doc);
            }
            ensure_codex_agents_defaults(&mut doc);
            ensure_codex_multi_agent_reserved_schema_compatible(
                &mut doc,
                CodexSubagentVersion::V2,
                false,
            );
        }
        _ => {
            let should_remove = doc
                .get("model_catalog_json")
                .and_then(|item| item.as_str())
                .map(codex_model_catalog_path_is_cc_switch_owned)
                .unwrap_or(false);
            if should_remove {
                doc.as_table_mut().remove("model_catalog_json");
            }
            // Inline provider models and marked history-alias models are
            // generated CCSwitch projections, independent of whether the
            // catalog pointer itself is user-owned. Remove them when this
            // projection relinquishes catalog ownership, but preserve any
            // external catalog pointer above.
            remove_active_codex_provider_models(&mut doc);
            remove_managed_codex_history_alias_models(&mut doc);
            // The standalone marker is CCSwitch-owned state just like the
            // managed pointer. Clear it whenever this projection relinquishes
            // catalog ownership, including direct no-catalog calls that do not
            // pass through provider-merge cleanup.
            remove_codex_empty_catalog_revision_marker(&mut doc);
        }
    }

    Ok(doc.to_string())
}

/// 判断当前配置是否启用了至少一条 MultiRouter 路由。
///
/// 多路路由把不同模型放在同一个 Codex provider 下。此时顶层窗口或压缩阈值会被
/// Codex 无条件套用到每个模型，必须让每个 catalog 模型自己的元数据生效。
fn codex_multi_router_is_enabled(settings: &Value) -> bool {
    let Some(routing) = settings.get("codexRouting") else {
        return false;
    };
    if routing
        .get("enabled")
        .and_then(Value::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }
    routing
        .get("routes")
        .and_then(Value::as_array)
        .is_some_and(|routes| !routes.is_empty())
}

/// 判断当前 MultiRouter 是否包含需要跨 provider 投递的启用 route。
///
/// 混合路由仍保留 Multi-Agent V2，并切到 CCSwitchMulti 管理的 `agents`
/// namespace，使出站 schema 清理与第三方 child 投影命中同一条托管兼容链。
/// `agents` 本身不会让 Codex 直接构造明文 `agent_message`；真正的可移植性来自
/// 代理在父请求前移除 `message.encrypted`，再在 child 请求边界投影其文本容器。
/// 旧 route 没有认证来源时按跨 provider 处理。
fn codex_multi_router_requires_non_reserved_agent_namespace(settings: &Value) -> bool {
    let Some(routing) = settings.get("codexRouting") else {
        return false;
    };
    if routing
        .get("enabled")
        .and_then(Value::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }

    let routes = routing
        .get("routes")
        .and_then(Value::as_array)
        .or_else(|| routing.as_array());
    routes.into_iter().flatten().any(|route| {
        route
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && !codex_route_uses_official_agent_backend(route)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexSubagentVersion {
    V1,
    V2,
}

impl CodexSubagentVersion {
    fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }
}

/// 旧方案和非法值都保持当前 V2 行为；只有显式 `v1` 才启用兼容协议。
fn codex_subagent_version(settings: &Value) -> CodexSubagentVersion {
    match settings
        .get("codexRouting")
        .and_then(Value::as_object)
        .and_then(|routing| routing.get("subagentVersion"))
        .and_then(Value::as_str)
    {
        Some("v1") => CodexSubagentVersion::V1,
        _ => CodexSubagentVersion::V2,
    }
}

/// A reversible plan-level preference; saved per-profile policies remain canonical.
/// An active routing plan with no stored preference defaults to High. Explicit
/// `profile` remains the opt-out that restores saved per-profile behavior.
/// Settings without a routing object are not treated as Sub-Agent plans.
pub(crate) fn codex_subagent_reasoning_effort_override(
    settings: &Value,
) -> Option<SubagentReasoningEffort> {
    let routing = settings.get("codexRouting")?.as_object()?;
    crate::codex_multirouter::schema::parse_subagent_reasoning_effort(
        routing.get("subagentReasoningEffort"),
    )
    .ok()
    .flatten()
}

/// Never invent a model capability or remap an unsupported plan preference to
/// another effort. The same rule is shared by role projections and child requests.
pub(crate) fn codex_subagent_reasoning_effort_override_for_capability(
    settings: &Value,
    capability: &ResolvedSubagentReasoningCapability,
) -> Option<SubagentReasoningEffort> {
    let requested = codex_subagent_reasoning_effort_override(settings)?;
    if requested == SubagentReasoningEffort::Ultra
        && codex_subagent_version(settings) != CodexSubagentVersion::V2
    {
        return None;
    }
    (capability.support_kind == ReasoningSupportKind::EffortLevels
        && capability.codex_selectable_efforts.contains(&requested))
    .then_some(requested)
}

const CODEX_SUBAGENT_REASONING_OVERRIDE_UNSUPPORTED: &str =
    "subagent_reasoning_override_unsupported: the requested plan effort is not declared by this model; retained its saved profile/model reasoning policy";

fn codex_subagent_legacy_profile_effort(
    settings: &Value,
    spec: &CodexCatalogModelSpec,
) -> Option<SubagentReasoningEffort> {
    let profiles = settings
        .pointer("/codexRouting/subagentV2/profiles")
        .and_then(Value::as_object)?;
    let target_model = normalize_profile_key(&spec.model);
    profiles.iter().find_map(|(key, profile)| {
        let profile_model = profile.get("model").and_then(Value::as_str).unwrap_or(key);
        if normalize_profile_key(profile_model) != target_model
            && normalize_profile_key(key) != target_model
        {
            return None;
        }
        let override_effort = profile
            .pointer("/overrides/modelReasoningEffort")
            .and_then(Value::as_str)
            .or_else(|| {
                profile
                    .pointer("/questionnaire/reasoningEffort")
                    .and_then(Value::as_str)
                    .filter(|effort| *effort != "auto")
            });
        override_effort.and_then(|effort| effort.parse().ok())
    })
}

fn codex_subagent_legacy_reasoning_effort(
    settings: &Value,
    spec: &CodexCatalogModelSpec,
) -> Option<SubagentReasoningEffort> {
    let capability =
        crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
            spec.reasoning.as_ref(),
        );
    let explicit_profile = codex_subagent_legacy_profile_effort(settings, spec);
    let profile_opt_out = settings
        .pointer("/codexRouting/subagentReasoningEffort")
        .and_then(Value::as_str)
        == Some("profile");
    if profile_opt_out {
        return explicit_profile.or_else(|| codex_agent_reasoning_effort_for_spec(spec));
    }
    codex_subagent_reasoning_effort_override_for_capability(settings, &capability)
        .or(explicit_profile)
        .or_else(|| codex_agent_reasoning_effort_for_spec(spec))
}

/// 在官方同 slug 元数据合并完成后，把 MultiRouter 的所有模型统一投影为用户选择的协议。
fn apply_codex_multi_agent_transport_policy(catalog: &mut Value, settings: &Value) {
    if !codex_multi_router_is_enabled(settings) {
        return;
    }
    let version = codex_subagent_version(settings).as_str();
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return;
    };
    for model in models {
        let Some(model) = model.as_object_mut() else {
            continue;
        };
        model.insert("multi_agent_version".to_string(), json!(version));
        model.insert("multiAgentVersion".to_string(), json!(version));
        // Ultra 的主动委派语义仅存在于 V2。V1 中它只会被 Codex 降为 max，
        // 因此不要把 Ultra 暴露为可选入口，避免用户以为会自动调用 Sub-Agent。
        if version == "v1" {
            let ultra_default =
                declared_codex_picker_default_reasoning_effort(model) == Some("ultra");
            for field in CODEX_PICKER_REASONING_LEVEL_FIELDS {
                if let Some(levels) = model.get_mut(field).and_then(Value::as_array_mut) {
                    levels.retain(|level| codex_reasoning_effort_name(level) != Some("ultra"));
                }
            }
            if ultra_default {
                let fallback_default = codex_picker_reasoning_levels(model).and_then(|levels| {
                    let mut efforts = recognized_codex_picker_efforts(levels);
                    efforts
                        .clone()
                        .find(|effort| *effort == "max")
                        .or_else(|| efforts.next())
                        .map(str::to_owned)
                });
                write_codex_picker_default_reasoning_aliases(model, fallback_default.as_deref());
            }
            project_codex_picker_reasoning_aliases(model);
        }
    }
}

/// 移除会覆盖逐模型目录元数据的 MultiRouter 顶层字段。
///
/// 这只用于 CCSwitchMulti 托管的多模型路由。普通单模型 provider 仍可使用用户手写的
/// 顶层覆盖；不能把窗口改成最大值，否则长窗口切短窗口时会失去官方的预压缩保护。
fn remove_multi_router_context_overrides(doc: &mut DocumentMut) {
    doc.as_table_mut().remove("model_context_window");
    doc.as_table_mut().remove("model_auto_compact_token_limit");
}

/// 判断已解析的 Codex TOML 是否实际指向 CCSwitchMulti 的多模型路由 provider。
///
/// 接管写入会先改写 `model_provider`，因此不能只依赖 settings 中是否还保留
/// `codexRouting`；首次接管或热切换也必须清除全局覆盖。
fn codex_document_uses_multi_router(doc: &DocumentMut) -> bool {
    active_codex_model_provider_id(doc)
        .as_deref()
        .is_some_and(|id| id.eq_ignore_ascii_case(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID))
}

/// Project the hosted-tool toggle into Codex's native search mode.
fn set_codex_native_web_search_field(
    config_text: &str,
    settings: &Value,
    unsupported: bool,
) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    let enabled = settings
        .pointer("/hostedTools/webSearch/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if unsupported || !enabled {
        doc[CODEX_WEB_SEARCH_FIELD] = toml_edit::value(CODEX_WEB_SEARCH_DISABLED);
    } else {
        doc[CODEX_WEB_SEARCH_FIELD] = toml_edit::value("live");
    }

    Ok(doc.to_string())
}

/// 让 Codex multi_agent_v2 使用与当前路由拓扑兼容的工具 schema。
///
/// 新版 GPT/Codex 后端把 `collaboration.spawn_agent` 视为保留函数工具，
/// 并要求客户端提交的 schema 与后端配置完全一致。旧版 CCSwitchMulti 曾通过
/// `hide_spawn_agent_metadata=false` 暴露 `model` / `reasoning_effort` /
/// `service_tier` 参数；这些额外字段会让新模型直接拒绝请求。
///
/// CCSwitchMulti 通过 `~/.codex/agents/*.toml` 托管 role 文件固定子 Agent 模型，
/// 因此始终隐藏 metadata。混合官方/第三方路由统一使用非保留的 `agents`
/// namespace；这是代理出站移除 `message.encrypted` 和 child 请求投影共同覆盖的
/// 唯一托管 namespace，不能保留一个代理并不处理的自定义值。
fn ensure_codex_multi_agent_reserved_schema_compatible(
    doc: &mut DocumentMut,
    version: CodexSubagentVersion,
    mixed_provider_delivery: bool,
) {
    if doc.get("features").is_none() {
        doc["features"] = toml_edit::table();
    }
    let Some(features) = doc.get_mut("features").and_then(|item| item.as_table_mut()) else {
        return;
    };

    if features
        .get("multi_agent_v2")
        .and_then(|item| item.as_table())
        .is_none()
    {
        features["multi_agent_v2"] = toml_edit::table();
    }
    if let Some(multi_agent_v2) = features
        .get_mut("multi_agent_v2")
        .and_then(|item| item.as_table_mut())
    {
        match version {
            CodexSubagentVersion::V1 => {
                multi_agent_v2["enabled"] = toml_edit::value(false);
                return;
            }
            CodexSubagentVersion::V2 => {
                multi_agent_v2["enabled"] = toml_edit::value(true);
            }
        }
        multi_agent_v2["hide_spawn_agent_metadata"] = toml_edit::value(true);
        if mixed_provider_delivery {
            multi_agent_v2["tool_namespace"] = toml_edit::value("agents");
        }
    }
}

/// 补齐 Codex 官方 `[agents]` 运行上限。
///
/// MultiRouter 的子 Agent 通常会同时拉起 Qwen、DeepSeek 和 Spark 等多个角色；
/// 这里仅在用户未显式配置时写入保守默认值，已有 live 配置永远优先。
fn ensure_codex_agents_defaults(doc: &mut DocumentMut) {
    if doc.get("agents").is_none() {
        doc["agents"] = toml_edit::table();
    }
    let Some(agents) = doc.get_mut("agents").and_then(|item| item.as_table_mut()) else {
        return;
    };

    let max_concurrent_threads = agents
        .get("max_concurrent_threads_per_session")
        .and_then(|value| value.as_integer())
        .or_else(|| {
            agents
                .get("max_threads")
                .and_then(|value| value.as_integer())
        })
        .unwrap_or(CC_SWITCH_CODEX_AGENT_THREADS);
    agents.remove("max_threads");
    agents["max_concurrent_threads_per_session"] = toml_edit::value(max_concurrent_threads);
    if !agents.contains_key("max_depth") {
        agents["max_depth"] = toml_edit::value(CC_SWITCH_CODEX_AGENT_DEPTH);
    }
}

/// Result of the narrow, format-preserving repair used before a forced Codex switch.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLiveConfigRepairOutcome {
    pub config_text: String,
    pub repaired_fields: Vec<String>,
    pub warnings: Vec<String>,
}

/// Canonicalize legacy Codex fields without replacing the user's configuration document.
///
/// The caller is responsible for backing up and atomically writing the returned text. This
/// function intentionally edits only schema aliases CCSwitchMulti knows how to migrate. MCP,
/// projects, plugins, memories and user-authored agent configuration remain untouched.
pub fn repair_codex_live_config_text_for_force_switch(
    config_text: &str,
) -> Result<CodexLiveConfigRepairOutcome, AppError> {
    let normalized = normalize_codex_config_text_for_live_read(config_text)?;
    let mut doc = if normalized.trim().is_empty() {
        DocumentMut::new()
    } else {
        normalized
            .parse::<DocumentMut>()
            .map_err(|error| AppError::Message(format!("Invalid Codex config.toml: {error}")))?
    };
    let had_legacy_threads = doc
        .get("agents")
        .and_then(|item| item.as_table())
        .is_some_and(|agents| agents.contains_key("max_threads"));
    let had_canonical_threads = doc
        .get("agents")
        .and_then(|item| item.as_table())
        .is_some_and(|agents| agents.contains_key("max_concurrent_threads_per_session"));

    ensure_codex_agents_defaults(&mut doc);

    let mut repaired_fields = Vec::new();
    let mut warnings = Vec::new();
    if had_legacy_threads {
        repaired_fields.push("agents.max_threads".to_string());
        if had_canonical_threads {
            warnings.push(
                "Removed duplicate agents.max_threads alias; preserved max_concurrent_threads_per_session"
                    .to_string(),
            );
        }
    }
    if normalized != config_text {
        repaired_fields.push("notify".to_string());
        warnings.push("Escaped a legacy Windows notify path so the TOML remains valid".to_string());
    }

    let repaired = doc.to_string();
    validate_config_toml(&repaired)?;
    Ok(CodexLiveConfigRepairOutcome {
        config_text: repaired,
        repaired_fields,
        warnings,
    })
}

/// Restore user-owned root tables after the normal switch pipeline has projected CCSM state.
///
/// Existing post-switch values win; entries that disappeared solely because they are not in
/// CCSwitchMulti's database are filled from the pre-switch document. Provider/model routing is
/// deliberately excluded so stale endpoints or bearer tokens cannot be resurrected.
pub fn restore_codex_user_owned_tables_after_force_switch(
    before_switch: &str,
    after_switch: &str,
) -> Result<String, AppError> {
    let before = before_switch
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("Invalid pre-switch Codex config: {error}")))?;
    let mut after = after_switch
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("Invalid post-switch Codex config: {error}")))?;

    for key in ["mcp_servers", "projects", "plugins", "memories"] {
        let Some(original) = before.get(key) else {
            continue;
        };
        match after.as_table_mut().get_mut(key) {
            Some(current) => merge_missing_codex_toml_item(current, original),
            None => {
                after.as_table_mut().insert(key, original.clone());
            }
        }
    }

    Ok(after.to_string())
}

/// 根据模型 slug 生成官方 custom agent 的稳定角色名。
fn codex_agent_role_name_for_model(model: &str) -> String {
    let normalized = model.trim().to_ascii_lowercase();
    if normalized == "qwen3.6" || normalized.starts_with("qwen") {
        return "qwen-local".to_string();
    }
    if deepseek_role_identity_for_model(&normalized) == Some("deepseek-v4-flash") {
        return "deepseek-flash".to_string();
    }
    if deepseek_role_identity_for_model(&normalized) == Some("deepseek-v4-pro") {
        return "deepseek-pro".to_string();
    }
    if normalized.contains("codex-spark") || normalized.contains("spark") {
        return "codex-spark-worker".to_string();
    }

    let mut slug = normalized
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    slug.trim_matches('-').to_string()
}

/// 生成 custom agent 的简短用途说明。
fn codex_agent_description_for_model(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("qwen") {
        return "Low-cost Qwen worker for read-heavy exploration, summaries, and bounded helper tasks.".to_string();
    }
    if deepseek_role_identity_for_model(&lower) == Some("deepseek-v4-flash") {
        return "DeepSeek V4 Flash worker for long-context code reading, read-heavy exploration, architecture tracing, parallel evidence collection, and lightweight verification.".to_string();
    }
    if deepseek_role_identity_for_model(&lower) == Some("deepseek-v4-pro") {
        return "DeepSeek V4 Pro worker for complex debugging, cross-module reasoning, architecture decisions, high-risk review, and complex implementation.".to_string();
    }
    if lower.contains("codex-spark") || lower.contains("spark") {
        return "Codex Spark worker for fast, focused edits, formatting, and quick verification."
            .to_string();
    }
    format!("CCSwitchMulti managed worker pinned to `{model}`.")
}

/// Return the only safe legacy-role effort pin: the validated catalog capability
/// default for this exact model. Model-name heuristics are deliberately forbidden
/// here because they can silently downgrade a provider or cross-wire another
/// provider's effort schema. Unknown, malformed, boolean-only, and unsupported
/// capabilities inherit Codex's normal model/session default instead.
fn codex_agent_reasoning_effort_for_spec(
    spec: &CodexCatalogModelSpec,
) -> Option<SubagentReasoningEffort> {
    let resolved = crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
        spec.reasoning.as_ref(),
    );
    if resolved.support_kind != ReasoningSupportKind::EffortLevels {
        return None;
    }
    let default_effort = resolved.provider_default_effort?;
    if !resolved.provider_accepted_efforts.contains(&default_effort)
        || !resolved.codex_selectable_efforts.contains(&default_effort)
    {
        return None;
    }
    Some(default_effort)
}

fn codex_agent_execution_guidance_for_model(model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    if deepseek_role_identity_for_model(&lower).is_some() {
        Some(DEEPSEEK_WINDOWS_EXECUTION_GUIDANCE)
    } else {
        None
    }
}

/// 为 role 文件写入更可读的昵称候选。
fn codex_agent_nickname_candidates_for_role(role: &str) -> Vec<&'static str> {
    if role.ends_with("qwen-local") {
        return vec!["Qwen Local", "Qwen Scout", "Local Worker"];
    }
    match role {
        "deepseek-flash" => vec!["DeepSeek Flash", "Flash Worker", "Long Context"],
        "deepseek-pro" => vec!["DeepSeek Pro", "Deep Reviewer", "Pro Worker"],
        "codex-spark-worker" => vec!["Spark Worker", "Fast Fix", "Quick Pass"],
        _ => vec!["CCSwitch Worker"],
    }
}

/// 判断已有 custom agent 文件是否由 CCSwitchMulti 管理。
fn codex_agent_file_is_cc_switch_managed(path: &Path) -> bool {
    fs::read_to_string(path)
        .is_ok_and(|content| codex_agent_content_is_cc_switch_managed(path, &content))
}

fn codex_agent_content_is_cc_switch_managed(path: &Path, content: &str) -> bool {
    if content.lines().next() != Some(CC_SWITCH_MANAGED_AGENT_MARKER) {
        return false;
    }
    let Ok(document) = content.parse::<toml::Value>() else {
        return false;
    };
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let provider = document.get("model_provider").and_then(toml::Value::as_str);
    document.get("name").and_then(toml::Value::as_str) == Some(stem)
        && document
            .get("model")
            .and_then(toml::Value::as_str)
            .is_some_and(|model| !model.trim().is_empty())
        && provider.is_some_and(|provider| {
            matches!(
                provider,
                "codex_model_router" | CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID
            )
        })
}

/// 判断旧版 CC Switch 生成但没有托管标记的 role 文件。
fn codex_agent_file_is_legacy_cc_switch_role(path: &Path, spec: &CodexCatalogModelSpec) -> bool {
    fs::read_to_string(path)
        .is_ok_and(|content| codex_agent_content_is_legacy_cc_switch_role(path, spec, &content))
}

fn codex_agent_content_is_legacy_cc_switch_role(
    path: &Path,
    spec: &CodexCatalogModelSpec,
    content: &str,
) -> bool {
    if content.lines().next() == Some(CC_SWITCH_MANAGED_AGENT_MARKER) {
        return false;
    }
    let Ok(document) = content.parse::<toml::Value>() else {
        return false;
    };
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let expected_description = codex_agent_description_for_model(&spec.model);
    let expected_nicknames = codex_agent_nickname_candidates_for_role(stem);
    document.get("name").and_then(toml::Value::as_str) == Some(stem)
        && document.get("model").and_then(toml::Value::as_str) == Some(spec.model.as_str())
        && document.get("model_provider").and_then(toml::Value::as_str)
            == Some("codex_model_router")
        && document.get("description").and_then(toml::Value::as_str)
            == Some(expected_description.as_str())
        && document
            .get("developer_instructions")
            .and_then(toml::Value::as_str)
            .is_some_and(|instructions| {
                instructions.contains(&format!(
                    "You are a CCSwitchMulti managed Codex subagent pinned to `{}`.",
                    spec.model
                ))
            })
        && document
            .get("nickname_candidates")
            .and_then(toml::Value::as_array)
            .is_some_and(|nicknames| {
                nicknames.len() == expected_nicknames.len()
                    && nicknames
                        .iter()
                        .zip(expected_nicknames)
                        .all(|(actual, expected)| actual.as_str() == Some(expected))
            })
        && document
            .get("model_context_window")
            .and_then(toml::Value::as_integer)
            == i64::try_from(spec.context_window).ok()
}

/// 为用户手写同名 role 选择一个不会覆盖的备用 role 名。
fn codex_managed_agent_role_name(
    base_role: &str,
    path: &Path,
    spec: &CodexCatalogModelSpec,
) -> String {
    if !path.exists()
        || codex_agent_file_is_cc_switch_managed(path)
        || codex_agent_file_is_legacy_cc_switch_role(path, spec)
    {
        return base_role.to_string();
    }

    format!("ccswitch-{base_role}")
}

/// 渲染官方 custom agent TOML。
fn render_codex_managed_agent_toml(role: &str, spec: &CodexCatalogModelSpec) -> String {
    render_codex_managed_agent_toml_with_effort(
        role,
        spec,
        codex_agent_reasoning_effort_for_spec(spec),
    )
}

fn render_codex_managed_agent_toml_with_effort(
    role: &str,
    spec: &CodexCatalogModelSpec,
    effort: Option<SubagentReasoningEffort>,
) -> String {
    let description = codex_agent_description_for_model(&spec.model);
    let execution_guidance = codex_agent_execution_guidance_for_model(&spec.model).unwrap_or("");
    let governance = subagent_governance_instructions();
    let effort_line = effort
        .map(|effort| format!("model_reasoning_effort = \"{}\"\n", effort.as_str()))
        .unwrap_or_default();
    let nicknames = codex_agent_nickname_candidates_for_role(role)
        .into_iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let model_provider = CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID;
    let context_window = spec.context_window;
    let model = &spec.model;

    format!(
        r#"{CC_SWITCH_MANAGED_AGENT_MARKER}
name = "{role}"
description = "{description}"
developer_instructions = """
You are a CCSwitchMulti managed Codex subagent pinned to `{model}`.
Stay within the delegated task, report concrete file paths and verification results, and escalate risky decisions to the parent agent.
Do not change unrelated files or override user-owned worktree changes.
{execution_guidance}
{governance}
"""
nickname_candidates = [{nicknames}]
model = "{model}"
model_provider = "{model_provider}"
{effort_line}model_context_window = {context_window}
"#
    )
}

#[derive(Debug)]
struct LegacyManagedAgentRole<'a> {
    requested_role_name: String,
    effective_role_name: String,
    path: PathBuf,
    spec: &'a CodexCatalogModelSpec,
}

/// 复用 legacy sync 的角色筛选与用户文件所有权解析，但不创建目录或写入文件。
fn inspect_legacy_codex_managed_agent_roles<'a>(
    specs: &'a [CodexCatalogModelSpec],
    agents_dir: &Path,
) -> Vec<LegacyManagedAgentRole<'a>> {
    let mut seen_roles = HashSet::new();
    let mut roles = Vec::new();
    for spec in specs {
        let requested_role_name = codex_agent_role_name_for_model(&spec.model);
        if requested_role_name.is_empty() {
            continue;
        }
        let base_path = agents_dir.join(format!("{requested_role_name}.toml"));
        let effective_role_name =
            codex_managed_agent_role_name(&requested_role_name, &base_path, spec);
        if !seen_roles.insert(effective_role_name.clone()) {
            continue;
        }
        let path = agents_dir.join(format!("{effective_role_name}.toml"));
        if path.exists()
            && !codex_agent_file_is_cc_switch_managed(&path)
            && !codex_agent_file_is_legacy_cc_switch_role(&path, spec)
        {
            continue;
        }
        roles.push(LegacyManagedAgentRole {
            requested_role_name,
            effective_role_name,
            path,
            spec,
        });
    }
    roles
}

enum CodexRoleFile {
    Missing,
    Regular(String),
    Other,
}

fn read_codex_role_file(path: &Path) -> CodexRoleFile {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            fs::read_to_string(path).map_or(CodexRoleFile::Other, CodexRoleFile::Regular)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => CodexRoleFile::Missing,
        _ => CodexRoleFile::Other,
    }
}

struct CodexRoleFileChange {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

fn write_codex_managed_agent_file_if_changed(
    path: &Path,
    content: String,
    legacy_spec: Option<&CodexCatalogModelSpec>,
    changes: &mut Vec<CodexRoleFileChange>,
) -> Result<(), AppError> {
    let before = match read_codex_role_file(path) {
        CodexRoleFile::Missing => None,
        CodexRoleFile::Regular(existing)
            if codex_agent_content_is_cc_switch_managed(path, &existing)
                || legacy_spec.is_some_and(|spec| {
                    codex_agent_content_is_legacy_cc_switch_role(path, spec, &existing)
                }) =>
        {
            Some(existing)
        }
        _ => return Ok(()),
    };
    // Avoid rewriting identical role TOML and creating Windows temporary backups.
    if before.as_deref() == Some(content.as_str()) {
        return Ok(());
    }
    write_text_file(path, &content)?;
    changes.push(CodexRoleFileChange {
        path: path.to_path_buf(),
        before,
        after: Some(content),
    });
    Ok(())
}

/// 同步 CCSwitchMulti 托管的官方 custom agent TOML 文件。
///
/// 已有用户手写同名文件不会被覆盖；这种情况下使用 `ccswitch-<role>` 作为托管角色名。
#[cfg(test)]
fn sync_codex_managed_agent_files(
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
) -> Result<(), AppError> {
    sync_codex_managed_agent_files_with_optional_settings(specs, version, None, &mut Vec::new())
}

fn sync_codex_managed_agent_files_with_optional_settings(
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
    settings: Option<&Value>,
    changes: &mut Vec<CodexRoleFileChange>,
) -> Result<(), AppError> {
    let agents_dir = get_codex_agents_dir();
    fs::create_dir_all(&agents_dir).map_err(|e| AppError::io(&agents_dir, e))?;

    if version == CodexSubagentVersion::V1 {
        return prune_stale_codex_managed_agent_files(&agents_dir, &HashSet::new(), changes);
    }

    let mut desired_paths = HashSet::new();
    for role in inspect_legacy_codex_managed_agent_roles(specs, &agents_dir) {
        desired_paths.insert(role.path.clone());
        let rendered = match settings {
            Some(settings) => render_codex_managed_agent_toml_with_effort(
                &role.effective_role_name,
                role.spec,
                codex_subagent_legacy_reasoning_effort(settings, role.spec),
            ),
            None => render_codex_managed_agent_toml(&role.effective_role_name, role.spec),
        };
        write_codex_managed_agent_file_if_changed(&role.path, rendered, Some(role.spec), changes)?;
    }

    prune_stale_codex_managed_agent_files(&agents_dir, &desired_paths, changes)?;

    Ok(())
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProviderClassificationContext {
    provider_kinds: HashMap<String, SubagentProviderKind>,
    provider_models: HashMap<String, HashSet<String>>,
}

impl ProviderClassificationContext {
    pub(crate) fn from_providers<'a>(providers: impl IntoIterator<Item = &'a Provider>) -> Self {
        #[cfg(test)]
        CODEX_PROVIDER_CLASSIFICATIONS.with(|count| count.set(count.get() + 1));

        let mut provider_kinds = HashMap::new();
        let mut provider_models = HashMap::new();
        for provider in providers {
            provider_kinds.insert(
                provider.id.clone(),
                if codex_provider_record_is_official(provider) {
                    SubagentProviderKind::Official
                } else {
                    SubagentProviderKind::ThirdParty
                },
            );
            let models = catalog_models(&provider.settings_config)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.get("model").and_then(Value::as_str))
                .map(|model| model.trim().to_ascii_lowercase())
                .filter(|model| !model.is_empty())
                .collect::<HashSet<_>>();
            provider_models.insert(provider.id.clone(), models);
        }
        Self {
            provider_kinds,
            provider_models,
        }
    }

    fn get(&self, provider_id: &str) -> Option<SubagentProviderKind> {
        self.provider_kinds.get(provider_id).copied()
    }
}

fn codex_resolve_route_with_mode_all<'a>(
    settings: &'a Value,
    model: &str,
    provider_context: Option<&ProviderClassificationContext>,
) -> Option<&'a Value> {
    if let Some(route) = resolve_codex_primary_route_from_settings(settings, model) {
        return Some(route);
    }
    let model = model.trim().to_ascii_lowercase();
    let context = provider_context?;
    settings
        .pointer("/codexRouting/routes")
        .and_then(Value::as_array)?
        .iter()
        .find(|route| {
            route
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                && route
                    .pointer("/modelSelection/mode")
                    .and_then(Value::as_str)
                    == Some("all")
                && codex_route_target_provider_id_from_route(route).is_some_and(|provider_id| {
                    context
                        .provider_models
                        .get(provider_id)
                        .is_some_and(|models| models.contains(&model))
                })
        })
}

pub(crate) fn codex_provider_record_is_official(provider: &Provider) -> bool {
    provider.category.as_deref() == Some("official")
        || is_codex_official_provider(provider)
        || crate::proxy::providers::provider_uses_native_codex_auth(provider)
        || provider.is_codex_oauth()
        || provider
            .settings_config
            .pointer("/auth/auth_mode")
            .and_then(Value::as_str)
            .is_some_and(|mode| mode.eq_ignore_ascii_case("chatgpt"))
        || provider
            .settings_config
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(|config| config.contains("chatgpt.com/backend-api/codex"))
}

pub(crate) fn codex_provider_classification_context(
    db: &crate::database::Database,
) -> Result<ProviderClassificationContext, AppError> {
    let providers = db.get_all_providers("codex")?;
    Ok(ProviderClassificationContext::from_providers(
        providers.values(),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RouteClassification {
    provider_kind: SubagentProviderKind,
    warning: Option<&'static str>,
}

fn codex_subagent_route_classification_with_context(
    settings: &Value,
    model: &str,
    provider_context: Option<&ProviderClassificationContext>,
) -> Option<RouteClassification> {
    let route = codex_resolve_route_with_mode_all(settings, model, provider_context)?;
    if let Some(target_provider_id) = codex_route_target_provider_id_from_route(route) {
        if let Some(provider_kind) =
            provider_context.and_then(|context| context.get(target_provider_id))
        {
            return Some(RouteClassification {
                provider_kind,
                warning: None,
            });
        }
        return Some(RouteClassification {
            provider_kind: if codex_route_uses_official_agent_backend(route) {
                SubagentProviderKind::Official
            } else {
                SubagentProviderKind::ThirdParty
            },
            warning: Some("target_provider_record_unavailable_inline_auth_fallback"),
        });
    }
    Some(RouteClassification {
        provider_kind: if codex_route_uses_official_agent_backend(route) {
            SubagentProviderKind::Official
        } else {
            SubagentProviderKind::ThirdParty
        },
        warning: None,
    })
}

fn occupied_user_codex_agent_names(agents_dir: &Path) -> Result<Vec<String>, AppError> {
    if !agents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(agents_dir).map_err(|error| AppError::io(agents_dir, error))? {
        let entry = entry.map_err(|error| AppError::io(agents_dir, error))?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("toml")
            || codex_agent_file_is_cc_switch_managed(&path)
        {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|value| value.to_str()) {
            names.push(stem.to_string());
        }
        if let Ok(contents) = fs::read_to_string(&path) {
            if let Some(declared_name) = contents
                .parse::<toml::Value>()
                .ok()
                .and_then(|document| document.get("name")?.as_str().map(ToString::to_string))
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
            {
                names.push(declared_name);
            }
        }
    }
    Ok(names)
}

#[derive(Debug)]
struct ConfiguredCodexSubagentCompilation {
    persisted: crate::codex_subagent_profiles::CodexSubagentV2,
    output: SubagentCompileOutput,
    route_classifications: HashMap<String, RouteClassification>,
    reasoning_capabilities: HashMap<String, ResolvedSubagentReasoningCapability>,
}

fn public_codex_subagent_validation_code(error: &SubagentCompileError) -> &str {
    let SubagentCompileError::Validation { code, .. } = error;
    if matches!(
        code.as_str(),
        "invalid_subagent_v2"
            | "missing_schema_version"
            | "unsupported_schema_version"
            | "invalid_selection_policy"
            | "missing_profiles"
            | "invalid_profiles"
            | "invalid_profile"
            | "missing_model"
            | "invalid_model"
            | "empty_model"
            | "missing_enabled"
            | "invalid_enabled"
            | "missing_questionnaire"
            | "invalid_questionnaire"
            | "missing_task_strengths"
            | "unknown_task_strength"
            | "strength_count"
            | "duplicate_task_strength"
            | "missing_optimization"
            | "invalid_optimization"
            | "missing_write_scope"
            | "invalid_write_scope"
            | "missing_preference"
            | "invalid_preference"
            | "missing_reasoning_effort"
            | "invalid_reasoning_effort"
            | "invalid_override_effort"
            | "missing_reasoning_policy"
            | "invalid_reasoning_policy"
            | "missing_fixed_reasoning_effort"
            | "unexpected_reasoning_effort"
            | "invalid_input_modalities"
            | "legacy_reasoning_effort_in_schema_v2"
            | "legacy_override_effort_in_schema_v2"
            | "invalid_overrides"
            | "missing_default_reasoning_effort"
            | "unsupported_reasoning_effort"
            | "reasoning_disable_unsupported"
            | "profile_key_model_mismatch"
            | "empty_description"
            | "empty_developer_instructions"
            | "nickname_count"
            | "empty_nickname"
            | "invalid_nickname"
            | "duplicate_nickname"
            | "empty_role_name"
            | "reserved_role_name"
            | "toml_serialization"
    ) {
        code
    } else {
        "invalid_configuration"
    }
}

fn codex_subagent_validation_error(error: &SubagentCompileError) -> AppError {
    AppError::InvalidInput(format!(
        "Codex subagent V2 configuration is invalid ({})",
        public_codex_subagent_validation_code(error)
    ))
}

fn compile_configured_codex_subagent_roles(
    settings: &Value,
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<Option<ConfiguredCodexSubagentCompilation>, AppError> {
    let Some(raw) = settings
        .get("codexRouting")
        .and_then(|value| value.get("subagentV2"))
    else {
        return Ok(None);
    };
    let persisted = parse_persisted_subagent_v2_tolerant(raw)
        .map_err(|error| codex_subagent_validation_error(&error))?;
    let mut route_classifications = HashMap::new();
    let catalog_models: Vec<SubagentCatalogModel> = specs
        .iter()
        .map(|spec| {
            let classification = codex_subagent_route_classification_with_context(
                settings,
                &spec.model,
                provider_context,
            );
            if let Some(warning) = classification.as_ref().and_then(|value| value.warning) {
                log::warn!(
                    "Codex subagent route classification warning for model {}: {warning}",
                    spec.model
                );
            }
            if let Some(classification) = classification.clone() {
                route_classifications
                    .insert(spec.model.to_ascii_lowercase(), classification.clone());
                // 别名键：profile 用旧 slug（deepseek-v4-flash）时也能查到
                // catalog 新 slug（deepseek-flash）的路由分类。
                if let Some(role_identity) = deepseek_role_identity_for_model(&spec.model) {
                    route_classifications.insert(role_identity.to_string(), classification);
                }
            }
            SubagentCatalogModel {
                model: spec.model.clone(),
                provider_kind: classification
                    .as_ref()
                    .map(|value| value.provider_kind)
                    .unwrap_or(SubagentProviderKind::ThirdParty),
                routable: classification.is_some(),
                context_window: spec.context_window,
                reasoning:
                    crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                        spec.reasoning.as_ref(),
                    ),
            }
        })
        .collect();
    let mut reasoning_capabilities: HashMap<String, _> = HashMap::new();
    for model in &catalog_models {
        reasoning_capabilities
            .entry(model.model.to_ascii_lowercase())
            .or_insert_with(|| model.reasoning.clone());
        // 别名键：profile 用旧 slug（deepseek-v4-flash）时也能查到
        // catalog 新 slug（deepseek-flash）的 reasoning 能力。
        if let Some(role_identity) = deepseek_role_identity_for_model(&model.model) {
            reasoning_capabilities
                .entry(role_identity.to_string())
                .or_insert_with(|| model.reasoning.clone());
        }
    }
    let mut compile_persisted = persisted.clone();
    for entry in &mut compile_persisted.profiles {
        let crate::codex_subagent_profiles::ParsedProfileEntry::Valid(profile) = entry else {
            continue;
        };
        if profile.input_modalities.is_some() {
            continue;
        }
        profile.input_modalities = specs
            .iter()
            .find(|spec| deepseek_role_models_match(&spec.model, &profile.model))
            .and_then(codex_subagent_profile_input_modalities)
            .map(|modalities| {
                modalities
                    .into_iter()
                    .filter_map(|value| match value.as_str() {
                        "text" => Some(crate::codex_subagent_profiles::InputModality::Text),
                        "image" => Some(crate::codex_subagent_profiles::InputModality::Image),
                        _ => None,
                    })
                    .collect()
            });
    }
    let mut output = compile_subagent_v2_profiles(&SubagentCompileRequest {
        subagent_version: if version == CodexSubagentVersion::V1 {
            ProfileSubagentVersion::V1
        } else {
            ProfileSubagentVersion::V2
        },
        persisted_subagent_v2: Some(compile_persisted),
        catalog_models,
        occupied_role_names: occupied_user_codex_agent_names(&get_codex_agents_dir())?,
    })
    .map_err(|error| codex_subagent_validation_error(&error))?;
    if codex_subagent_reasoning_effort_override(settings).is_some() {
        for role in &mut output.generated_roles {
            let effort = reasoning_capabilities
                .get(&role.model.to_ascii_lowercase())
                .and_then(|capability| {
                    codex_subagent_reasoning_effort_override_for_capability(settings, capability)
                });
            if let Some(effort) = effort {
                role.effort = Some(effort);
            } else {
                push_unique_warning(
                    &mut role.warnings,
                    CODEX_SUBAGENT_REASONING_OVERRIDE_UNSUPPORTED,
                );
            }
        }
    }
    Ok(Some(ConfiguredCodexSubagentCompilation {
        persisted,
        output,
        route_classifications,
        reasoning_capabilities,
    }))
}

fn validate_codex_subagent_reasoning_completeness(
    compilation: &ConfiguredCodexSubagentCompilation,
) -> Result<(), AppError> {
    let mut undeclared: Vec<String> = Vec::new();
    for (entry, compiled_status) in compilation
        .persisted
        .profiles
        .iter()
        .zip(compilation.output.profile_statuses.iter())
    {
        let crate::codex_subagent_profiles::ParsedProfileEntry::Valid(profile) = entry else {
            continue;
        };
        if !profile.enabled || compiled_status.status != SubagentProfileStatusCode::Routable {
            continue;
        }
        let capability = compilation
            .reasoning_capabilities
            .get(&profile.model.to_ascii_lowercase());
        if capability.is_none()
            || capability.is_some_and(|value| value.support_kind == ReasoningSupportKind::Unknown)
        {
            let model = profile.model.trim();
            if !model.is_empty()
                && !undeclared
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(model))
            {
                undeclared.push(model.to_string());
            }
        }
    }
    if undeclared.is_empty() {
        return Ok(());
    }
    undeclared.sort_by_key(|model| model.to_ascii_lowercase());
    Err(AppError::InvalidInput(format!(
        "Codex subagent V2 configuration is incomplete (unknown_reasoning_capability_requires_declaration): {}",
        undeclared.join(", ")
    )))
}

/// Only the app-owned marked region is compared at readback; user instructions
/// surrounding it may change independently. Duplicated or malformed markers fail closed.
fn codex_subagent_managed_policy_block(value: &str) -> Option<&str> {
    if value.matches(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN).count() != 1
        || value.matches(CC_SWITCH_SUBAGENT_V2_POLICY_END).count() != 1
    {
        return None;
    }
    let begin = value.find(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN)?;
    let end = value.find(CC_SWITCH_SUBAGENT_V2_POLICY_END)?;
    (begin < end).then(|| &value[begin..end + CC_SWITCH_SUBAGENT_V2_POLICY_END.len()])
}

fn strip_codex_subagent_v2_policy_block(value: &str) -> Result<String, AppError> {
    let malformed = || {
        AppError::InvalidInput(
            "Malformed CCSwitchMulti managed Sub-Agent policy markers; repair the marked block before projection"
                .to_string(),
        )
    };
    let mut remaining = value;
    let mut user_instructions = String::new();
    loop {
        let begin = remaining.find(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN);
        let end = remaining.find(CC_SWITCH_SUBAGENT_V2_POLICY_END);
        let Some(begin) = begin else {
            if end.is_some() {
                return Err(malformed());
            }
            user_instructions.push_str(remaining);
            return Ok(user_instructions);
        };
        if end.is_some_and(|end| end < begin) {
            return Err(malformed());
        }
        let owned = &remaining[begin + CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN.len()..];
        let end = owned
            .find(CC_SWITCH_SUBAGENT_V2_POLICY_END)
            .ok_or_else(malformed)?;
        if owned[..end].contains(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN) {
            return Err(malformed());
        }
        let before = &remaining[..begin];
        // Publication owns exactly this separator, not any user indentation,
        // leading/trailing whitespace, code block, or suffix around the policy.
        let before = before.strip_suffix("\n\n").unwrap_or(before);
        user_instructions.push_str(before);
        remaining = &owned[end + CC_SWITCH_SUBAGENT_V2_POLICY_END.len()..];
    }
}

fn codex_subagent_parent_governance_instructions() -> String {
    format!(
        "{}\nBefore every spawn, including custom roles and built-in `default`, `worker`, or `explorer`, explicitly carry the current repository/user restrictions, delegated task and file scope, shared-resource owner, allowed actions, and forbidden lifecycle mutations in the child message. Relay any exact action explicitly authorized by the human user and the applicable repository policy; neither parent nor child may invent authorization or widen those restrictions. Do not rely on full conversation history or role/model defaults to communicate this contract. If the scope, resource owner, or authorization is unclear, require the child to stop and ask the parent before any side effect. Include the requirement to report side effects, reuse existing shared services/artifacts, and avoid duplicate services or artifacts in every spawn. Do not assign release authority based on model or built-in role; final integration and release decisions stay with the parent subject to the same explicit user and repository authorization.",
        subagent_governance_instructions(),
    )
}

/// A role description is authored data, never an app-owned marker boundary.
/// Escape only reserved tokens in this derived listing; persisted prose and role
/// TOML keep their exact canonical description.
fn codex_subagent_parent_role_description(description: &str) -> String {
    description
        .replace(
            CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN,
            &CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN.replacen('[', "\\u005b", 1),
        )
        .replace(
            CC_SWITCH_SUBAGENT_V2_POLICY_END,
            &CC_SWITCH_SUBAGENT_V2_POLICY_END.replacen('[', "\\u005b", 1),
        )
}

fn render_codex_subagent_v2_parent_policy(
    compilation: &ConfiguredCodexSubagentCompilation,
) -> Option<String> {
    if compilation.output.generated_roles.is_empty() {
        return None;
    }
    let selection_policy = match compilation.persisted.selection_policy {
        crate::codex_subagent_profiles::SelectionPolicy::Balanced => "balanced",
        crate::codex_subagent_profiles::SelectionPolicy::OfficialFirst => "official_first",
        crate::codex_subagent_profiles::SelectionPolicy::ThirdPartyFirst => "third_party_first",
    };
    let mut lines = vec![
        CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN.to_string(),
        format!(
            "CCSwitchMulti Sub-Agent V2 selection policy is `{selection_policy}`. When the user requests delegation, compare the task with every CCSwitchMulti custom role below before choosing a built-in role. Follow each role's preferred, eligible, or fallback boundary exactly."
        ),
        "When a matching preferred custom role exists, select it through `agent_type` instead of `default`, `worker`, or `explorer`. Use built-in roles for delegated tasks outside the custom roles' allowed scope or when the configured policy keeps the task on the official/current path. Selecting a built-in role does not grant integration, lifecycle, or release authority.".to_string(),
        "For CCSwitchMulti custom roles, use `fork_turns=none` or a positive turn count, never `fork_turns=all`. If the runtime rejects a custom role because of fork-history compatibility, retry the same `agent_type` with a compatible `fork_turns`; never drop `agent_type` as a workaround.".to_string(),
        "Available CCSwitchMulti custom roles:".to_string(),
    ];
    for role in &compilation.output.generated_roles {
        lines.push(format!(
            "- If the task matches this guidance, select `{}` via `agent_type`: {}",
            role.effective_role_name,
            codex_subagent_parent_role_description(&role.description),
        ));
        if let Some(effort) = role.effort {
            lines.push(format!(
                "  Reasoning for `{}` is pinned to `{}`. Omit `reasoning_effort` in the spawn call so the role configuration applies; do not copy a higher parent effort over this pin unless the user explicitly requests an override.",
                role.effective_role_name, effort.as_str()
            ));
        }
    }
    lines.push(CC_SWITCH_SUBAGENT_V2_POLICY_END.to_string());
    Some(lines.join("\n"))
}

fn project_codex_subagent_v2_parent_instructions(
    settings: &Value,
    config_text: &str,
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<String, AppError> {
    let mut doc = if config_text.trim().is_empty() {
        DocumentMut::new()
    } else {
        config_text
            .parse::<DocumentMut>()
            .map_err(|error| AppError::Message(format!("Invalid Codex config.toml: {error}")))?
    };
    let existing = match doc.get("developer_instructions") {
        Some(item) => item.as_str().ok_or_else(|| {
            AppError::Message(
                "Invalid Codex config.toml: developer_instructions must be a string".to_string(),
            )
        })?,
        None => "",
    };
    let user_instructions = strip_codex_subagent_v2_policy_block(existing)?;
    let mut policy = if version == CodexSubagentVersion::V2 {
        compile_configured_codex_subagent_roles(settings, specs, version, provider_context)?
            .as_ref()
            .and_then(render_codex_subagent_v2_parent_policy)
    } else {
        None
    };
    // Governance is independent of V1/V2, profile presence, and reasoning effort.
    // Native/built-in paths need the same explicit delegation boundary as custom roles.
    let governance = codex_subagent_parent_governance_instructions();
    policy = Some(match policy {
        Some(policy) => policy.replace(
            CC_SWITCH_SUBAGENT_V2_POLICY_END,
            &format!("{governance}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"),
        ),
        None => format!(
            "{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\n{governance}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"
        ),
    });
    if let Some(effort) = codex_subagent_reasoning_effort_override(settings) {
        let guidance = format!(
            "CCSwitchMulti Sub-Agent reasoning override is `{}`. Use the configured child effort independently of the parent effort. Apply the selected child effort to custom and built-in Sub-Agents only when the child model's declared capability supports it. For unsupported models, retain the saved profile/model policy. Keep the parent/session reasoning setting and saved profiles intact.",
            effort.as_str(),
        );
        policy = Some(match policy {
            Some(policy) => policy.replace(
                CC_SWITCH_SUBAGENT_V2_POLICY_END,
                &format!("{guidance}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"),
            ),
            None => format!(
                "{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\n{guidance}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"
            ),
        });
    }
    let projected = match policy {
        Some(policy) if user_instructions.is_empty() => policy,
        Some(policy) => format!("{user_instructions}\n\n{policy}"),
        None => user_instructions,
    };
    if projected.is_empty() {
        doc.as_table_mut().remove("developer_instructions");
    } else {
        // Do not retain an existing multiline representation. Codex Desktop's
        // notify updater scans line-shaped assignments and can mistake a line
        // inside developer instructions for the root `notify` setting. A fresh
        // value uses an escaped representation, so instruction text cannot be
        // rewritten as live configuration on a later Desktop startup.
        let basic_repr = serde_json::to_string(&projected).map_err(|error| {
            AppError::Message(format!(
                "Failed to encode Codex developer instructions: {error}"
            ))
        })?;
        let projected_value = basic_repr.parse::<toml_edit::Value>().map_err(|error| {
            AppError::Message(format!(
                "Failed to encode Codex developer instructions: {error}"
            ))
        })?;
        doc.as_table_mut().remove("developer_instructions");
        doc["developer_instructions"] = toml_edit::Item::Value(projected_value);
    }
    Ok(doc.to_string())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentV2ReconcileAction {
    SyncCatalog,
    RemoveAllInvalid,
    RecoverAllInvalidFromCatalog,
    PruneUnroutable,
}

fn codex_subagent_profile_input_modalities(spec: &CodexCatalogModelSpec) -> Option<Vec<String>> {
    if spec.text_only {
        return Some(vec!["text".to_string()]);
    }
    spec.input_modalities.as_ref().and_then(|modalities| {
        let has_text = modalities
            .iter()
            .any(|value| value.eq_ignore_ascii_case("text"));
        let has_image = modalities
            .iter()
            .any(|value| value.eq_ignore_ascii_case("image"));
        if has_text && has_image {
            Some(vec!["text".to_string(), "image".to_string()])
        } else if has_text {
            Some(vec!["text".to_string()])
        } else {
            None
        }
    })
}

fn routable_codex_subagent_catalog(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Vec<(String, String, Option<Vec<String>>)> {
    codex_catalog_model_specs(settings, "")
        .into_iter()
        .filter(|spec| {
            codex_resolve_route_with_mode_all(settings, &spec.model, provider_context).is_some()
        })
        .map(|spec| {
            let input_modalities = codex_subagent_profile_input_modalities(&spec);
            (
                normalize_profile_key(&spec.model),
                spec.model,
                input_modalities,
            )
        })
        .filter(|(identity, _, _)| !identity.is_empty())
        .collect()
}

pub(crate) fn hydrate_codex_subagent_v2_input_modalities(
    settings: &Value,
    raw_subagent_v2: &Value,
) -> Value {
    // Catalog-derived input modalities are runtime metadata, not profile state.
    // Keeping them out of persistence prevents a stale catalog snapshot from
    // being mistaken for a user override after MultiRouter refreshes a model.
    let _ = settings;
    raw_subagent_v2.clone()
}

fn catalog_profile_draft(
    model: &str,
    enabled_preferred: bool,
    input_modalities: Option<&[String]>,
    reasoning_capability: Option<&ResolvedSubagentReasoningCapability>,
) -> Result<Value, AppError> {
    // New profiles prefer requested High, falling back to Max only when High
    // is not declared. This initializer does not cap explicit choices or alter
    // saved profiles. Existing profiles never pass through this initializer
    // during catalog sync.
    let default_effort = reasoning_capability
        .filter(|capability| capability.support_kind == ReasoningSupportKind::EffortLevels)
        .and_then(|capability| {
            [
                // The Sub-Agent product control intentionally exposes only
                // provider-native Max and High. Ultra remains explicit V2
                // orchestration and lower tiers are not implicit fallbacks.
                SubagentReasoningEffort::High,
                SubagentReasoningEffort::Max,
            ]
            .into_iter()
            .find(|effort| capability.codex_selectable_efforts.contains(effort))
        });
    let default_reasoning = match default_effort {
        Some(effort) => json!({ "policy": "fixed", "effort": effort }),
        None => json!({ "policy": "delegated" }),
    };
    let identity = normalize_profile_key(model);
    let defaults = serde_json::to_value(initialize_legacy_subagent_v2().map_err(|error| {
        AppError::Message(format!(
            "Unable to initialize Codex subagent defaults: {error:?}"
        ))
    })?)
    .map_err(|error| AppError::Message(format!("Unable to serialize defaults: {error}")))?;
    // DeepSeek 角色 slug 别名（deepseek-flash ≡ deepseek-v4-flash）指向同一角色：
    // 用 canonical 角色 slug 取默认 preset，再钉回 catalog 实际 slug。
    let preset_key: &str = match deepseek_role_identity_for_model(model) {
        Some(canonical) => canonical,
        None => identity.as_str(),
    };
    if let Some(mut preset) = defaults
        .pointer(&format!("/profiles/{preset_key}"))
        .cloned()
    {
        preset["model"] = Value::String(model.to_string());
        preset["enabled"] = Value::Bool(enabled_preferred);
        preset["reasoning"] = default_reasoning;
        if !enabled_preferred {
            preset["questionnaire"]["preference"] = Value::String("eligible".to_string());
        }
        let _ = input_modalities;
        return Ok(preset);
    }
    let profile = json!({
        "model": model,
        "enabled": false,
        "questionnaire": {
            "taskStrengths": ["repository_exploration"],
            "optimization": "balanced",
            "writeScope": "read_only",
            "preference": "eligible"
        },
        "reasoning": default_reasoning
    });
    let _ = input_modalities;
    Ok(profile)
}

pub(crate) fn initialize_codex_subagent_v2_for_candidate(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<Value, AppError> {
    let mut initialized = json!({
        "schemaVersion": 2,
        "selectionPolicy": "balanced",
        "profiles": {}
    });
    let profiles = initialized
        .get_mut("profiles")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::Message("Initialized profiles are not an object".to_string()))?;
    let reasoning_capabilities = get_codex_subagent_reasoning_capabilities_from_settings(settings);
    for (identity, model, input_modalities) in
        routable_codex_subagent_catalog(settings, provider_context)
    {
        let preferred = deepseek_role_identity_for_model(&model).is_some();
        profiles.insert(
            identity,
            catalog_profile_draft(
                &model,
                preferred,
                input_modalities.as_deref(),
                reasoning_capabilities.get(&model),
            )?,
        );
    }
    Ok(initialized)
}

fn profile_is_strictly_valid_under_identity(
    schema_version: &Value,
    selection_policy: &Value,
    identity: &str,
    raw_profile: &Value,
) -> bool {
    let mut profiles = serde_json::Map::new();
    profiles.insert(identity.to_string(), raw_profile.clone());
    let candidate = json!({
        "schemaVersion": schema_version,
        "selectionPolicy": selection_policy,
        "profiles": profiles
    });
    parse_persisted_subagent_v2(&candidate).is_ok()
}

pub(crate) fn reconcile_codex_subagent_v2_for_candidate(
    settings: &Value,
    action: CodexSubagentV2ReconcileAction,
    draft: Option<&Value>,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<Value, AppError> {
    let source = draft.ok_or_else(|| {
        AppError::InvalidInput("Reconcile actions require the current subagentV2 draft".to_string())
    })?;
    let parsed = parse_persisted_subagent_v2_tolerant(source)
        .map_err(|error| codex_subagent_validation_error(&error))?;
    let invalid = parsed
        .profiles
        .iter()
        .filter_map(|entry| match entry {
            ParsedProfileEntry::Invalid { key, raw, .. } => Some((
                key.clone(),
                raw.get("model")
                    .and_then(Value::as_str)
                    .map(normalize_profile_key)
                    .filter(|identity| !identity.is_empty()),
            )),
            ParsedProfileEntry::Valid(_) => None,
        })
        .collect::<Vec<_>>();
    let mut valid_identities = parsed
        .profiles
        .iter()
        .filter_map(|entry| match entry {
            ParsedProfileEntry::Valid(profile) => Some(normalize_profile_key(&profile.model)),
            ParsedProfileEntry::Invalid { .. } => None,
        })
        .collect::<HashSet<_>>();
    let mut reconciled = serde_json::to_value(&parsed)
        .map_err(|error| AppError::Message(format!("Unable to serialize profiles: {error}")))?;
    let schema_version = reconciled["schemaVersion"].clone();
    let selection_policy = reconciled["selectionPolicy"].clone();
    let profiles = reconciled
        .get_mut("profiles")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::Message("Reconciled profiles are not an object".to_string()))?;
    let routable = routable_codex_subagent_catalog(settings, provider_context);
    let reasoning_capabilities = get_codex_subagent_reasoning_capabilities_from_settings(settings);
    let mut routable_by_identity = routable
        .iter()
        .map(|(identity, model, modalities)| {
            (identity.clone(), (model.clone(), modalities.clone()))
        })
        .collect::<HashMap<_, _>>();
    // DeepSeek 角色 slug 别名（deepseek-flash ≡ deepseek-v4-flash）：prune/recover
    // 必须与 V2 编译器的别名匹配口径一致，否则 alias profile 会被误删或恢复失败。
    for (_identity, model, modalities) in &routable {
        if let Some(role_identity) = deepseek_role_identity_for_model(model) {
            routable_by_identity
                .entry(role_identity.to_string())
                .or_insert_with(|| (model.clone(), modalities.clone()));
        }
    }

    match action {
        CodexSubagentV2ReconcileAction::SyncCatalog => {
            let existing_identities = parsed
                .profiles
                .iter()
                .map(|entry| match entry {
                    ParsedProfileEntry::Valid(profile) => normalize_profile_key(&profile.model),
                    ParsedProfileEntry::Invalid { key, raw, .. } => raw
                        .get("model")
                        .and_then(Value::as_str)
                        .map(normalize_profile_key)
                        .filter(|identity| !identity.is_empty())
                        .unwrap_or_else(|| normalize_profile_key(key)),
                })
                .collect::<HashSet<_>>();
            for (identity, model, input_modalities) in routable {
                if existing_identities.contains(&identity) {
                    continue;
                }
                if codex_subagent_route_classification_with_context(
                    settings,
                    &model,
                    provider_context,
                )
                .is_some_and(|classification| {
                    classification.provider_kind == SubagentProviderKind::Official
                }) {
                    continue;
                }
                let preferred = deepseek_role_identity_for_model(&model).is_some();
                profiles.insert(
                    identity,
                    catalog_profile_draft(
                        &model,
                        preferred,
                        input_modalities.as_deref(),
                        reasoning_capabilities.get(&model),
                    )?,
                );
            }
        }
        CodexSubagentV2ReconcileAction::RemoveAllInvalid => {
            for (key, _) in invalid {
                profiles.shift_remove(&key);
            }
        }
        CodexSubagentV2ReconcileAction::RecoverAllInvalidFromCatalog => {
            let mut invalid_by_key = invalid.into_iter().collect::<HashMap<_, _>>();
            let current_profiles = std::mem::take(profiles);
            for (key, raw_profile) in current_profiles {
                let Some(identity) = invalid_by_key.remove(&key) else {
                    profiles.insert(key, raw_profile);
                    continue;
                };
                let Some(identity) = identity else {
                    profiles.insert(key, raw_profile);
                    continue;
                };
                let Some((model, input_modalities)) = routable_by_identity.get(&identity) else {
                    profiles.insert(key, raw_profile);
                    continue;
                };
                if !valid_identities.insert(identity.clone()) {
                    continue;
                }
                let recovered = if profile_is_strictly_valid_under_identity(
                    &schema_version,
                    &selection_policy,
                    &identity,
                    &raw_profile,
                ) {
                    raw_profile
                } else {
                    catalog_profile_draft(
                        model,
                        false,
                        input_modalities.as_deref(),
                        reasoning_capabilities.get(model),
                    )?
                };
                profiles.insert(identity, recovered);
            }
        }
        CodexSubagentV2ReconcileAction::PruneUnroutable => {
            // 删除模型已离开可路由 catalog 的 profile（parse-valid 但 unroutable）。
            // 这是显式“与目录同步”动作：用户主动要求让 V2 列表跟随 MultiRouter 模型库。
            let keys: Vec<String> = profiles.keys().cloned().collect();
            for key in keys {
                let identity = profiles
                    .get(&key)
                    .and_then(|raw| raw.get("model"))
                    .and_then(Value::as_str)
                    .map(normalize_profile_key)
                    .filter(|identity| !identity.is_empty())
                    .unwrap_or_else(|| normalize_profile_key(&key));
                if !routable_by_identity.contains_key(&identity) {
                    profiles.shift_remove(&key);
                }
            }
        }
    }
    Ok(hydrate_codex_subagent_v2_input_modalities(
        settings,
        &reconciled,
    ))
}

pub(crate) fn validate_codex_subagent_v2_candidate(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    require_strict_storage: bool,
) -> Result<(), AppError> {
    let raw = settings
        .pointer("/codexRouting/subagentV2")
        .ok_or_else(|| {
            AppError::InvalidInput("Candidate has no subagentV2 document".to_string())
        })?;
    if require_strict_storage {
        parse_persisted_subagent_v2(raw)
            .map_err(|error| codex_subagent_validation_error(&error))?;
    } else {
        parse_persisted_subagent_v2_tolerant(raw)
            .map_err(|error| codex_subagent_validation_error(&error))?;
    }
    let specs = codex_catalog_model_specs(settings, "");
    let compilation = compile_configured_codex_subagent_roles(
        settings,
        &specs,
        codex_subagent_version(settings),
        provider_context,
    )?;
    if let Some(compilation) = compilation.as_ref() {
        validate_codex_subagent_reasoning_completeness(compilation)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentProfileStatusMode {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentProfileGenerationSource {
    LegacyManagedRoles,
    ConfiguredProfiles,
    InactiveV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentProfileStatusCode {
    Generated,
    Disabled,
    Unroutable,
    Invalid,
    Collision,
    InactiveV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentNonGenerationReason {
    Disabled,
    Unroutable,
    Invalid,
    Collision,
    InactiveV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentFieldSource {
    Automatic,
    Override,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentProfileFieldSources {
    role_name: CodexSubagentFieldSource,
    description: CodexSubagentFieldSource,
    developer_instructions: CodexSubagentFieldSource,
    nickname_candidates: CodexSubagentFieldSource,
    model_reasoning_effort: CodexSubagentFieldSource,
}

/// 输入能力（纯文本 vs 多模态）判定链中，最终结论的来源。
///
/// 用户遇到问题时不需要理解整条判定链，只需要知道"这个结论是哪一段给的"。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexSubagentInputModalitySource {
    /// profile 里显式声明的 inputModalities（与 catalog 推导值不同，视为用户覆盖）
    ProfileExplicit,
    /// route 能力声明（MultiRouter 规则侧覆盖项）
    Route,
    /// 模型 catalog 条目声明（inputModalities/supportsImage/textOnly）
    Catalog,
    /// 内置"已确认纯文本"模型名注册表
    NameRegistry,
    /// 没有任何来源声明，结论为未知
    Unknown,
}

/// 判定链中单个来源的声明，用于把整条链逐段呈现给用户。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentModalityDeclaration {
    source: CodexSubagentInputModalitySource,
    /// 该来源声明的模态：["text"] / ["text","image"]；None 表示该来源未声明
    #[serde(skip_serializing_if = "Option::is_none")]
    declared: Option<Vec<String>>,
    /// 该来源的声明是否被采纳（赢得判定）
    adopted: bool,
}

/// 输入能力判定链的完整呈现：最终结论 + 来源 + 逐段声明 + 冲突。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentInputModalityInfo {
    /// 最终模态：["text"] / ["text","image"]；None 表示未知
    #[serde(skip_serializing_if = "Option::is_none")]
    modalities: Option<Vec<String>>,
    /// 最终结论的来源
    source: CodexSubagentInputModalitySource,
    /// 判定链逐段声明（按优先级：profile > route > catalog > 名字注册表）
    declarations: Vec<CodexSubagentModalityDeclaration>,
    /// 各来源声明不一致时的人类可读冲突说明
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentProfileStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_kind: Option<SubagentProviderKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    routable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    field_sources: Option<CodexSubagentProfileFieldSources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_modality: Option<CodexSubagentInputModalityInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_role_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective_role_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role_file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_reasoning_effort: Option<SubagentReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_policy: Option<SubagentReasoningRuntimePolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_capability: Option<ResolvedSubagentReasoningCapability>,
    status: CodexSubagentProfileStatusCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    non_generation_reason: Option<CodexSubagentNonGenerationReason>,
    warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentProfileStatuses {
    mode: CodexSubagentProfileStatusMode,
    generation_source: CodexSubagentProfileGenerationSource,
    profiles: Vec<CodexSubagentProfileStatus>,
    warnings: Vec<String>,
}

fn public_subagent_status_code(
    status: SubagentProfileStatusCode,
) -> CodexSubagentProfileStatusCode {
    match status {
        SubagentProfileStatusCode::Routable => CodexSubagentProfileStatusCode::Generated,
        SubagentProfileStatusCode::Disabled => CodexSubagentProfileStatusCode::Disabled,
        SubagentProfileStatusCode::Unroutable => CodexSubagentProfileStatusCode::Unroutable,
        SubagentProfileStatusCode::Invalid => CodexSubagentProfileStatusCode::Invalid,
        SubagentProfileStatusCode::Collision => CodexSubagentProfileStatusCode::Collision,
        SubagentProfileStatusCode::InactiveV1 => CodexSubagentProfileStatusCode::InactiveV1,
    }
}

fn public_subagent_non_generation_reason(
    reason: SubagentDiagnosticReasonCode,
) -> CodexSubagentNonGenerationReason {
    match reason {
        SubagentDiagnosticReasonCode::Disabled => CodexSubagentNonGenerationReason::Disabled,
        SubagentDiagnosticReasonCode::Unroutable => CodexSubagentNonGenerationReason::Unroutable,
        SubagentDiagnosticReasonCode::Invalid => CodexSubagentNonGenerationReason::Invalid,
        SubagentDiagnosticReasonCode::Collision => CodexSubagentNonGenerationReason::Collision,
        SubagentDiagnosticReasonCode::InactiveV1 => CodexSubagentNonGenerationReason::InactiveV1,
    }
}

fn field_source(present: bool) -> CodexSubagentFieldSource {
    if present {
        CodexSubagentFieldSource::Override
    } else {
        CodexSubagentFieldSource::Automatic
    }
}

fn configured_profile_field_sources(
    profile: &crate::codex_subagent_profiles::ParsedCodexSubagentProfile,
) -> CodexSubagentProfileFieldSources {
    CodexSubagentProfileFieldSources {
        role_name: field_source(profile.overrides.role_name.is_some()),
        description: field_source(profile.overrides.description.is_some()),
        developer_instructions: field_source(profile.overrides.developer_instructions.is_some()),
        nickname_candidates: field_source(profile.overrides.nickname_candidates.is_some()),
        model_reasoning_effort: field_source(
            profile.reasoning.policy == SubagentReasoningRuntimePolicy::Fixed,
        ),
    }
}

/// 从能力对象（route capabilities 或 catalog 条目）提取其正向声明的模态。
/// 优先级：inputModalities 数组 > supportsImage/vision 布尔 > textOnly 布尔（仅 true 视为声明）。
/// textOnly=false 是否定声明（"非纯文本"），不视为对模态的正向声明，返回 None。
fn declared_modalities_from_capabilities(capabilities: &Value) -> Option<Vec<String>> {
    if let Some(items) = capabilities
        .get("inputModalities")
        .or_else(|| capabilities.get("input_modalities"))
        .and_then(Value::as_array)
    {
        let normalized: Vec<String> = items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToString::to_string)
            .collect();
        if !normalized.is_empty() {
            return Some(normalized);
        }
    }
    if let Some(supports) = capabilities
        .get("supportsImage")
        .or_else(|| capabilities.get("supports_image"))
        .or_else(|| capabilities.get("vision"))
        .and_then(Value::as_bool)
    {
        return Some(if supports {
            vec!["text".to_string(), "image".to_string()]
        } else {
            vec!["text".to_string()]
        });
    }
    if capabilities
        .get("textOnly")
        .or_else(|| capabilities.get("text_only"))
        .and_then(Value::as_bool)
        .is_some_and(|text_only| text_only)
    {
        return Some(vec!["text".to_string()]);
    }
    None
}

/// 把 profile 的 InputModality 枚举转成字符串列表（["text"] / ["text","image"]）。
fn profile_input_modalities_as_strings(
    modalities: Option<&[SubagentInputModality]>,
) -> Option<Vec<String>> {
    let items = modalities?;
    let normalized: Vec<String> = items
        .iter()
        .map(|modality| match modality {
            SubagentInputModality::Text => "text".to_string(),
            SubagentInputModality::Image => "image".to_string(),
        })
        .collect();
    (!normalized.is_empty()).then_some(normalized)
}

fn format_modality_label(modalities: &[String]) -> &'static str {
    if modalities.iter().any(|m| m.eq_ignore_ascii_case("image")) {
        "文本+图像"
    } else {
        "纯文本"
    }
}

/// 检测判定链各来源之间的模态声明冲突，返回人类可读说明。
fn detect_modality_conflict(
    profile: Option<&[String]>,
    route: Option<&[String]>,
    catalog: Option<&[String]>,
    name: Option<&[String]>,
) -> Option<String> {
    let sources: [(&str, Option<&[String]>); 4] = [
        ("profile", profile),
        ("route", route),
        ("模型目录", catalog),
        ("内置注册表", name),
    ];
    let declared: Vec<(&str, &[String])> = sources
        .into_iter()
        .filter_map(|(label, value)| value.map(|value| (label, value)))
        .collect();
    if declared.len() < 2 {
        return None;
    }
    let first = declared[0].1;
    if declared.iter().all(|(_, value)| *value == first) {
        return None;
    }
    let parts: Vec<String> = declared
        .iter()
        .map(|(label, value)| format!("{label} 声明{}", format_modality_label(value)))
        .collect();
    Some(format!("输入能力声明冲突：{}", parts.join("，")))
}

/// 解析输入能力判定链：最终结论 + 来源 + 逐段声明 + 冲突。
///
/// 最终模态 = profile 的 inputModalities（hydration 后，即实际用于角色生成的值）；
/// 若 profile 未声明则回退到 catalog 推导值。来源归属：profile 值与 catalog 推导值
/// 不同视为用户覆盖（ProfileExplicit），否则按 route > catalog > 名字注册表 > 未知归属。
fn resolve_input_modality_provenance(
    settings: &Value,
    profile: &crate::codex_subagent_profiles::ParsedCodexSubagentProfile,
) -> CodexSubagentInputModalityInfo {
    let model = &profile.model;
    let profile_declared = profile_input_modalities_as_strings(profile.input_modalities.as_deref());

    let route_caps = codex_routing_capabilities_for_model(settings, model);
    let route_declared = route_caps.and_then(declared_modalities_from_capabilities);
    let catalog_caps = codex_catalog_capabilities_for_model(settings, model);
    let catalog_declared = catalog_caps.and_then(declared_modalities_from_capabilities);
    let name_declared = crate::model_capabilities::is_confirmed_text_only_model(model)
        .then(|| vec!["text".to_string()]);

    // 这里只接受 catalog 自己的显式能力字段。不要把 catalog spec 中由
    // 模型名注册表或 route 推导出的 text_only 再归属给 catalog，否则来源
    // 展示会把 name_registry/route 的证据伪装成 catalog 声明。
    let catalog_effective = catalog_declared;

    // 唯一的生效优先级：用户显式 profile > route > catalog > 名字注册表。
    // 即使 profile 恰好与 catalog 相同，它仍然是用户明确选择，不能因为
    // route 发生冲突就把“来源”标成 route、却继续返回 profile 的值。
    let (modalities, source) = if let Some(value) = profile_declared.clone() {
        (
            Some(value),
            CodexSubagentInputModalitySource::ProfileExplicit,
        )
    } else if let Some(value) = route_declared.clone() {
        (Some(value), CodexSubagentInputModalitySource::Route)
    } else if let Some(value) = catalog_effective.clone() {
        (Some(value), CodexSubagentInputModalitySource::Catalog)
    } else if let Some(value) = name_declared.clone() {
        (Some(value), CodexSubagentInputModalitySource::NameRegistry)
    } else {
        (None, CodexSubagentInputModalitySource::Unknown)
    };

    let conflict = detect_modality_conflict(
        profile_declared.as_deref(),
        route_declared.as_deref(),
        catalog_effective.as_deref(),
        name_declared.as_deref(),
    );

    let declarations = vec![
        CodexSubagentModalityDeclaration {
            source: CodexSubagentInputModalitySource::ProfileExplicit,
            declared: profile_declared,
            adopted: source == CodexSubagentInputModalitySource::ProfileExplicit,
        },
        CodexSubagentModalityDeclaration {
            source: CodexSubagentInputModalitySource::Route,
            declared: route_declared,
            adopted: source == CodexSubagentInputModalitySource::Route,
        },
        CodexSubagentModalityDeclaration {
            source: CodexSubagentInputModalitySource::Catalog,
            declared: catalog_effective,
            adopted: source == CodexSubagentInputModalitySource::Catalog,
        },
        CodexSubagentModalityDeclaration {
            source: CodexSubagentInputModalitySource::NameRegistry,
            declared: name_declared,
            adopted: source == CodexSubagentInputModalitySource::NameRegistry,
        },
    ];

    CodexSubagentInputModalityInfo {
        modalities,
        source,
        declarations,
        conflict,
    }
}

fn absolute_codex_role_path(path: &Path) -> Result<String, AppError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                AppError::Message(format!("Unable to resolve current directory: {error}"))
            })?
            .join(path)
    };
    Ok(absolute.to_string_lossy().into_owned())
}

fn push_unique_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|existing| existing == warning) {
        warnings.push(warning.to_string());
    }
}

fn configured_codex_subagent_profile_statuses(
    settings: &Value,
    compilation: ConfiguredCodexSubagentCompilation,
    agents_dir: &Path,
) -> Result<(Vec<CodexSubagentProfileStatus>, Vec<String>), AppError> {
    let expected_profile_count = compilation.persisted.profiles.len();
    let compiled_status_count = compilation.output.profile_statuses.len();
    let mut generated_roles = compilation.output.generated_roles.into_iter();
    let mut profiles = Vec::with_capacity(expected_profile_count);
    let mut aggregate_warnings = Vec::new();

    for (entry, compiled_status) in compilation
        .persisted
        .profiles
        .iter()
        .zip(compilation.output.profile_statuses.iter())
    {
        let status = public_subagent_status_code(compiled_status.status);
        let non_generation_reason = compiled_status
            .reason
            .map(public_subagent_non_generation_reason);
        let crate::codex_subagent_profiles::ParsedProfileEntry::Valid(profile) = entry else {
            profiles.push(CodexSubagentProfileStatus {
                profile_key: None,
                model: None,
                provider_kind: None,
                enabled: None,
                routable: false,
                field_sources: None,
                input_modality: None,
                requested_role_name: None,
                effective_role_name: None,
                role_file_path: None,
                model_provider: None,
                model_reasoning_effort: None,
                reasoning_policy: None,
                reasoning_capability: None,
                status,
                non_generation_reason,
                warnings: Vec::new(),
            });
            continue;
        };

        let classification = compilation
            .route_classifications
            .get(&profile.model.to_ascii_lowercase());
        let mut warnings = Vec::new();
        if let Some(warning) = classification.and_then(|value| value.warning) {
            push_unique_warning(&mut warnings, warning);
            push_unique_warning(&mut aggregate_warnings, warning);
        }
        let mut public_status = CodexSubagentProfileStatus {
            profile_key: Some(compiled_status.key.clone()),
            model: compiled_status.model.clone(),
            provider_kind: classification.map(|value| value.provider_kind),
            enabled: Some(profile.enabled),
            routable: false,
            field_sources: Some(configured_profile_field_sources(profile)),
            input_modality: Some(resolve_input_modality_provenance(settings, profile)),
            requested_role_name: None,
            effective_role_name: None,
            role_file_path: None,
            model_provider: None,
            model_reasoning_effort: None,
            reasoning_policy: Some(profile.reasoning.policy),
            reasoning_capability: compilation
                .reasoning_capabilities
                .get(&profile.model.to_ascii_lowercase())
                .cloned(),
            status,
            non_generation_reason,
            warnings,
        };
        if compiled_status.status == SubagentProfileStatusCode::Routable {
            let role = generated_roles.next().ok_or_else(|| {
                AppError::Message(
                    "Codex subagent compiler omitted a generated role for a routable status"
                        .to_string(),
                )
            })?;
            public_status.routable = true;
            public_status.requested_role_name = Some(role.requested_role_name);
            public_status.effective_role_name = Some(role.effective_role_name.clone());
            public_status.role_file_path = Some(absolute_codex_role_path(
                &agents_dir.join(format!("{}.toml", role.effective_role_name)),
            )?);
            public_status.model_provider = Some(role.model_provider);
            public_status.model_reasoning_effort = role.effort;
            for warning in role.warnings {
                push_unique_warning(&mut public_status.warnings, &warning);
                push_unique_warning(&mut aggregate_warnings, &warning);
            }
        }
        profiles.push(public_status);
    }

    if profiles.len() != expected_profile_count
        || profiles.len() != compiled_status_count
        || generated_roles.next().is_some()
    {
        return Err(AppError::Message(
            "Codex subagent compiler returned inconsistent profile status metadata".to_string(),
        ));
    }
    Ok((profiles, aggregate_warnings))
}

fn legacy_codex_subagent_profile_statuses(
    settings: &Value,
    specs: &[CodexCatalogModelSpec],
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<(Vec<CodexSubagentProfileStatus>, Vec<String>), AppError> {
    let agents_dir = get_codex_agents_dir();
    let mut profiles = Vec::new();
    let mut aggregate_warnings = Vec::new();
    for role in inspect_legacy_codex_managed_agent_roles(specs, &agents_dir) {
        let classification = codex_subagent_route_classification_with_context(
            settings,
            &role.spec.model,
            provider_context,
        );
        let mut warnings = Vec::new();
        if let Some(warning) = classification.as_ref().and_then(|value| value.warning) {
            push_unique_warning(&mut warnings, warning);
            push_unique_warning(&mut aggregate_warnings, warning);
        }
        let capability =
            crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                role.spec.reasoning.as_ref(),
            );
        if codex_subagent_reasoning_effort_override(settings).is_some()
            && codex_subagent_reasoning_effort_override_for_capability(settings, &capability)
                .is_none()
        {
            push_unique_warning(&mut warnings, CODEX_SUBAGENT_REASONING_OVERRIDE_UNSUPPORTED);
            push_unique_warning(
                &mut aggregate_warnings,
                CODEX_SUBAGENT_REASONING_OVERRIDE_UNSUPPORTED,
            );
        }
        profiles.push(CodexSubagentProfileStatus {
            profile_key: None,
            model: Some(role.spec.model.clone()),
            provider_kind: classification.as_ref().map(|value| value.provider_kind),
            enabled: None,
            routable: classification.is_some(),
            field_sources: None,
            input_modality: None,
            requested_role_name: Some(role.requested_role_name),
            effective_role_name: Some(role.effective_role_name),
            role_file_path: Some(absolute_codex_role_path(&role.path)?),
            model_provider: Some(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID.to_string()),
            model_reasoning_effort: codex_subagent_legacy_reasoning_effort(settings, role.spec),
            reasoning_policy: None,
            reasoning_capability: None,
            status: CodexSubagentProfileStatusCode::Generated,
            non_generation_reason: None,
            warnings,
        });
    }
    Ok((profiles, aggregate_warnings))
}

fn get_codex_subagent_profile_statuses_with_context(
    settings_config: Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<CodexSubagentProfileStatuses, AppError> {
    let version = codex_subagent_version(&settings_config);
    let mode = if version == CodexSubagentVersion::V1 {
        CodexSubagentProfileStatusMode::V1
    } else {
        CodexSubagentProfileStatusMode::V2
    };
    let specs = codex_catalog_model_specs(&settings_config, "");
    match compile_configured_codex_subagent_roles(
        &settings_config,
        &specs,
        version,
        provider_context,
    )? {
        Some(compilation) => {
            let (profiles, warnings) = configured_codex_subagent_profile_statuses(
                &settings_config,
                compilation,
                &get_codex_agents_dir(),
            )?;
            Ok(CodexSubagentProfileStatuses {
                mode,
                generation_source: if version == CodexSubagentVersion::V1 {
                    CodexSubagentProfileGenerationSource::InactiveV1
                } else {
                    CodexSubagentProfileGenerationSource::ConfiguredProfiles
                },
                profiles,
                warnings,
            })
        }
        None if version == CodexSubagentVersion::V1 => Ok(CodexSubagentProfileStatuses {
            mode,
            generation_source: CodexSubagentProfileGenerationSource::InactiveV1,
            profiles: Vec::new(),
            warnings: Vec::new(),
        }),
        None => {
            let (profiles, warnings) =
                legacy_codex_subagent_profile_statuses(&settings_config, &specs, provider_context)?;
            Ok(CodexSubagentProfileStatuses {
                mode,
                generation_source: CodexSubagentProfileGenerationSource::LegacyManagedRoles,
                profiles,
                warnings,
            })
        }
    }
}

fn get_codex_subagent_profile_statuses_from_db(
    db: &crate::database::Database,
    settings_config: Value,
) -> Result<CodexSubagentProfileStatuses, String> {
    let provider_context = codex_provider_classification_context(db)
        .map_err(|error| format!("Unable to load Codex provider records: {error}"))?;
    get_codex_subagent_profile_statuses_with_context(settings_config, Some(&provider_context))
        .map_err(|error| format!("Unable to inspect Codex subagent profiles: {error}"))
}

fn get_codex_subagent_reasoning_capabilities_from_settings(
    settings: &Value,
) -> BTreeMap<String, ResolvedSubagentReasoningCapability> {
    codex_catalog_model_specs(settings, "")
        .into_iter()
        .map(|spec| {
            let capability =
                crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                    spec.reasoning.as_ref(),
                );
            (spec.model, capability)
        })
        .collect()
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn get_codex_subagent_reasoning_capabilities(
    settingsConfig: Value,
) -> BTreeMap<String, ResolvedSubagentReasoningCapability> {
    get_codex_subagent_reasoning_capabilities_from_settings(&settingsConfig)
}

/// P3：单模型推理能力解析结果（与 catalog/请求/Sub-Agent 同源）。
///
/// 返回 resolved capability + 来源 + 指纹 + 当前检测候选状态，供模型卡片
/// 展示与 unknown 状态动作（重新检测/采用检测结果）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexModelReasoningResolution {
    pub model: String,
    pub capability: Option<crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability>,
    pub source: String,
    pub fingerprint: String,
    pub resolved: ResolvedSubagentReasoningCapability,
    /// 是否存在有效 TTL 检测候选快照（供「采用检测结果」动作）。
    pub has_detection_candidate: bool,
    pub detection: Option<crate::reasoning_capabilities::ProviderCapabilitySnapshot>,
}

fn codex_model_reasoning_resolver<'a>(
    settings_config: &'a Value,
    provider_id: &'a str,
) -> impl Fn(&str) -> CodexModelReasoningResolution + 'a {
    let library = crate::reasoning_capabilities::catalog::global_library();
    let official_models = codex_official_models_snapshot().unwrap_or_default();
    let platform = crate::reasoning_capabilities::provider_metadata::detect_platform_from_settings(
        settings_config,
    );
    move |model| {
        let model = model.trim();
        let detection = std::cell::RefCell::new(None);
        let resolved = crate::reasoning_capabilities::resolve_codex_model_capability_for_settings(
            settings_config,
            platform,
            Some(provider_id),
            model,
            library.as_deref(),
            &official_models,
            |candidate| {
                let snapshot = crate::reasoning_capabilities::current_detection_for_settings(
                    settings_config,
                    provider_id,
                    candidate,
                );
                if detection.borrow().is_none()
                    && snapshot
                        .as_ref()
                        .and_then(crate::reasoning_capabilities::snapshot_to_capability)
                        .is_some()
                {
                    *detection.borrow_mut() = snapshot.clone();
                }
                snapshot
            },
        );
        let detection = detection.into_inner();
        let resolved_capability =
            crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                resolved.capability.as_ref(),
            );
        CodexModelReasoningResolution {
            model: model.to_string(),
            capability: resolved.capability,
            source: resolved.source.as_str().to_string(),
            fingerprint: resolved.fingerprint,
            resolved: resolved_capability,
            has_detection_candidate: detection.is_some(),
            detection,
        }
    }
}

fn resolve_codex_model_reasoning_capability_value(
    settings_config: &Value,
    provider_id: &str,
    model: &str,
) -> CodexModelReasoningResolution {
    codex_model_reasoning_resolver(settings_config, provider_id)(model)
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn resolve_codex_model_reasoning_capability(
    settingsConfig: Value,
    providerId: String,
    model: String,
) -> CodexModelReasoningResolution {
    resolve_codex_model_reasoning_capability_value(&settingsConfig, &providerId, &model)
}

#[tauri::command]
#[allow(non_snake_case)]
pub async fn resolve_codex_model_reasoning_capabilities(
    settingsConfig: Value,
    providerId: String,
    models: Vec<String>,
) -> Result<Vec<CodexModelReasoningResolution>, String> {
    if models.is_empty() {
        return Ok(Vec::new());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let resolve = codex_model_reasoning_resolver(&settingsConfig, &providerId);
        models.iter().map(|model| resolve(model)).collect()
    })
    .await
    .map_err(|_| "Unable to resolve model reasoning capabilities".to_string())
}

/// Bind freshly generated maintained preset declarations to their original
/// transport. The frontend calls this only on explicit preset selection, never
/// when loading, saving, or refreshing an existing provider's catalog.
#[tauri::command]
#[allow(non_snake_case)]
pub fn bind_codex_preset_reasoning_evidence(mut settingsConfig: Value) -> Value {
    use crate::codex_multirouter::catalog::read_catalog;
    let Some(mut catalog) = read_catalog(&settingsConfig).cloned() else {
        return settingsConfig;
    };
    if let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) {
        for entry in models {
            let Some(capability) =
                crate::proxy::providers::codex_reasoning::reasoning_capability_from_model_entry(
                    entry,
                )
            else {
                continue;
            };
            // Only freshly selected maintained preset declarations belong at
            // this generation boundary. Never reauthorize fetched or explicit
            // user declarations merely because they passed through the form.
            if capability.source.as_deref() != Some("builtin") {
                continue;
            }
            let scope = entry
                .get("model")
                .and_then(Value::as_str)
                .and_then(|model| {
                    crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
                        &settingsConfig,
                        model,
                    )
                });
            if let Some(reasoning) = entry.get_mut("reasoning").and_then(Value::as_object_mut) {
                reasoning.remove("evidenceScope");
                if let Some(scope) = scope.and_then(|scope| serde_json::to_value(scope).ok()) {
                    reasoning.insert("evidenceScope".into(), scope);
                }
            }
        }
    }
    if let Some(settings) = settingsConfig.as_object_mut() {
        settings.insert("modelCatalog".into(), catalog);
        settings.remove("model_catalog");
    }
    settingsConfig
}

/// P3：触发单模型只读检测（异步，调用发现适配器并写入 TTL 缓存）。
#[tauri::command]
#[allow(non_snake_case)]
pub async fn trigger_codex_model_reasoning_detection(
    provider: crate::provider::Provider,
    model: String,
) -> Result<crate::reasoning_capabilities::DiscoveryOutcome, String> {
    let model = model.trim().to_string();
    let outcome = crate::reasoning_capabilities::provider_metadata::discover_provider_capability(
        &provider, &model,
    )
    .await;
    if let crate::reasoning_capabilities::DiscoveryOutcome::Found(snapshot) = &outcome {
        let mut cache = crate::reasoning_capabilities::detection_cache()
            .lock()
            .expect("detection cache poisoned");
        cache.insert(snapshot.clone());
    }
    Ok(outcome)
}

/// P4：只读 reasoning inspect 的稳定诊断项。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningDiagnostic {
    pub level: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningProviderSummary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningInspectResponse {
    pub schema_version: u32,
    pub request_id: String,
    pub revision: String,
    pub provider: CodexReasoningProviderSummary,
    pub model: String,
    pub persisted: Value,
    pub resolved: CodexModelReasoningResolution,
    pub codex_projection: Value,
    pub provider_projection: Value,
    pub diagnostics: Vec<CodexReasoningDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningListItem {
    pub model: String,
    pub source: String,
    pub fingerprint: String,
    pub resolved: ResolvedSubagentReasoningCapability,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningProviderList {
    pub provider: CodexReasoningProviderSummary,
    pub revision: String,
    pub items: Vec<CodexReasoningListItem>,
    pub diagnostics: Vec<CodexReasoningDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningListResponse {
    pub schema_version: u32,
    pub request_id: String,
    pub providers: Vec<CodexReasoningProviderList>,
    pub diagnostics: Vec<CodexReasoningDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningValidationResponse {
    pub schema_version: u32,
    pub request_id: String,
    pub revision: String,
    pub provider: CodexReasoningProviderSummary,
    pub valid: bool,
    pub model_count: usize,
    pub diagnostics: Vec<CodexReasoningDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexReasoningExportResponse {
    pub schema_version: u32,
    pub request_id: String,
    pub revision: String,
    pub redacted: bool,
    pub provider: CodexReasoningProviderSummary,
    pub models: Vec<Value>,
    pub provider_reasoning: Option<crate::provider::CodexChatReasoningConfig>,
    pub diagnostics: Vec<CodexReasoningDiagnostic>,
}

fn reasoning_provider_summary(provider: &Provider) -> CodexReasoningProviderSummary {
    CodexReasoningProviderSummary {
        id: provider.id.clone(),
        name: provider.name.clone(),
    }
}

fn reasoning_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn reasoning_revision(provider: &Provider) -> String {
    use sha2::{Digest, Sha256};

    let input = json!({
        "providerId": provider.id,
        "providerName": provider.name,
        "models": catalog_models(&provider.settings_config)
            .map(|models| Value::Array(models.to_vec()))
            .unwrap_or_else(|| Value::Array(Vec::new())),
        "providerReasoning": provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_chat_reasoning.clone()),
    });
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&input).unwrap_or_default());
    hex::encode(hasher.finalize())
}

fn codex_catalog_spec_for_model(settings: &Value, model: &str) -> Option<CodexCatalogModelSpec> {
    codex_catalog_model_specs(settings, "")
        .into_iter()
        .find(|spec| spec.model.eq_ignore_ascii_case(model.trim()))
}

fn reasoning_persisted_projection(
    spec: Option<&CodexCatalogModelSpec>,
    provider: &Provider,
) -> Value {
    json!({
        "model": spec.map(|spec| json!({
            "model": spec.model,
            "displayName": spec.display_name,
            "upstreamModel": spec.upstream_model,
            "reasoning": spec.reasoning,
        })),
        "providerReasoning": provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_chat_reasoning.clone()),
    })
}

fn reasoning_diagnostics(
    spec: Option<&CodexCatalogModelSpec>,
    resolution: &CodexModelReasoningResolution,
) -> Vec<CodexReasoningDiagnostic> {
    let mut diagnostics = Vec::new();
    if spec.is_none() {
        diagnostics.push(CodexReasoningDiagnostic {
            level: "warning".into(),
            code: "model_not_in_catalog".into(),
            message: "模型不在当前 Provider 的 modelCatalog 中，解析结果仅供诊断。".into(),
        });
    }
    if resolution.source == "unknown" {
        diagnostics.push(CodexReasoningDiagnostic {
            level: "warning".into(),
            code: "unknown_capability".into(),
            message: "没有足够的模型能力证据，将使用服务端默认且不注入推理参数。".into(),
        });
    }
    diagnostics
}

fn build_codex_reasoning_inspect(
    provider: &Provider,
    model: &str,
) -> CodexReasoningInspectResponse {
    let model = model.trim().to_string();
    let spec = codex_catalog_spec_for_model(&provider.settings_config, &model);
    let resolved = resolve_codex_model_reasoning_capability_value(
        &provider.settings_config,
        &provider.id,
        &model,
    );
    let provider_reasoning = crate::proxy::providers::resolve_codex_chat_reasoning_config(
        provider,
        &json!({ "model": model }),
    );
    let diagnostics = reasoning_diagnostics(spec.as_ref(), &resolved);

    CodexReasoningInspectResponse {
        schema_version: 1,
        request_id: reasoning_request_id(),
        revision: reasoning_revision(provider),
        provider: reasoning_provider_summary(provider),
        model: model.clone(),
        persisted: reasoning_persisted_projection(spec.as_ref(), provider),
        codex_projection: json!({
            "source": resolved.source,
            "fingerprint": resolved.fingerprint,
            "resolved": resolved.resolved,
        }),
        provider_projection: json!({
            "platform": crate::reasoning_capabilities::provider_metadata::detect_platform(provider),
            "model": model,
            "reasoning": provider_reasoning,
        }),
        resolved,
        diagnostics,
    }
}

fn build_codex_reasoning_provider_list(provider: &Provider) -> CodexReasoningProviderList {
    let specs = codex_catalog_model_specs(&provider.settings_config, "");
    let items = specs
        .iter()
        .map(|spec| {
            let resolved = resolve_codex_model_reasoning_capability_value(
                &provider.settings_config,
                &provider.id,
                &spec.model,
            );
            CodexReasoningListItem {
                model: spec.model.clone(),
                source: resolved.source,
                fingerprint: resolved.fingerprint,
                resolved: resolved.resolved,
            }
        })
        .collect::<Vec<_>>();
    let mut diagnostics = Vec::new();
    if specs.is_empty() {
        diagnostics.push(CodexReasoningDiagnostic {
            level: "warning".into(),
            code: "no_models".into(),
            message: "Provider 没有可检查的 modelCatalog 模型。".into(),
        });
    }
    if items.iter().any(|item| item.source == "unknown") {
        diagnostics.push(CodexReasoningDiagnostic {
            level: "warning".into(),
            code: "unknown_capability".into(),
            message: "至少一个模型的推理能力未知。".into(),
        });
    }
    CodexReasoningProviderList {
        provider: reasoning_provider_summary(provider),
        revision: reasoning_revision(provider),
        items,
        diagnostics,
    }
}

fn build_codex_reasoning_validation(provider: &Provider) -> CodexReasoningValidationResponse {
    let models = catalog_models(&provider.settings_config)
        .map(|models| models.to_vec())
        .unwrap_or_default();
    let mut diagnostics = Vec::new();
    for model in &models {
        let model_name = model
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("<missing>");
        if let Some(reasoning) = model.get("reasoning") {
            let parsed = serde_json::from_value::<
                crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability,
            >(reasoning.clone())
            .ok()
            .and_then(|capability| capability.validate().ok().map(|_| capability));
            if parsed.is_none() {
                diagnostics.push(CodexReasoningDiagnostic {
                    level: "error".into(),
                    code: "invalid_reasoning_declaration".into(),
                    message: format!("模型 {model_name} 的 reasoning 声明无法通过 schema 校验。"),
                });
            }
        }
    }
    let listing = build_codex_reasoning_provider_list(provider);
    diagnostics.extend(listing.diagnostics);
    CodexReasoningValidationResponse {
        schema_version: 1,
        request_id: reasoning_request_id(),
        revision: reasoning_revision(provider),
        provider: reasoning_provider_summary(provider),
        valid: !diagnostics.iter().any(|item| item.level == "error"),
        model_count: models.len(),
        diagnostics,
    }
}

fn build_codex_reasoning_export(provider: &Provider) -> CodexReasoningExportResponse {
    let models = codex_catalog_model_specs(&provider.settings_config, "")
        .iter()
        .map(|spec| {
            json!({
                "model": spec.model,
                "displayName": spec.display_name,
                "upstreamModel": spec.upstream_model,
                "reasoning": spec.reasoning,
            })
        })
        .collect::<Vec<_>>();
    CodexReasoningExportResponse {
        schema_version: 1,
        request_id: reasoning_request_id(),
        revision: reasoning_revision(provider),
        redacted: true,
        provider: reasoning_provider_summary(provider),
        models,
        provider_reasoning: provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_chat_reasoning.clone()),
        diagnostics: Vec::new(),
    }
}

fn codex_provider_for_readonly(state: &AppState, provider_id: &str) -> Result<Provider, String> {
    let providers =
        ProviderService::list(state, AppType::Codex).map_err(|error| error.to_string())?;
    providers
        .get(provider_id.trim())
        .cloned()
        .ok_or_else(|| format!("Codex Provider 不存在: {}", provider_id.trim()))
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn inspect_codex_reasoning_capability(
    appState: State<'_, AppState>,
    providerId: String,
    model: String,
) -> Result<CodexReasoningInspectResponse, String> {
    let provider = codex_provider_for_readonly(appState.inner(), &providerId)?;
    Ok(build_codex_reasoning_inspect(&provider, &model))
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn list_codex_reasoning_capabilities(
    appState: State<'_, AppState>,
    providerId: Option<String>,
) -> Result<CodexReasoningListResponse, String> {
    let providers = ProviderService::list(appState.inner(), AppType::Codex)
        .map_err(|error| error.to_string())?;
    let selected = providerId
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mut provider_lists = Vec::new();
    for provider in providers.values() {
        if selected.is_some_and(|id| id != provider.id) {
            continue;
        }
        provider_lists.push(build_codex_reasoning_provider_list(provider));
    }
    Ok(CodexReasoningListResponse {
        schema_version: 1,
        request_id: reasoning_request_id(),
        providers: provider_lists,
        diagnostics: Vec::new(),
    })
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn validate_codex_reasoning_provider(
    appState: State<'_, AppState>,
    providerId: String,
) -> Result<CodexReasoningValidationResponse, String> {
    let provider = codex_provider_for_readonly(appState.inner(), &providerId)?;
    Ok(build_codex_reasoning_validation(&provider))
}

/// Validate an unsaved Codex Provider candidate before the generic provider
/// form submits it. This uses the same strict compiler/route/reasoning gate as
/// `ProviderService::add` and `ProviderService::update`, but never writes.
#[tauri::command]
#[allow(non_snake_case)]
pub fn validate_codex_subagent_v2_provider_candidate(
    appState: State<'_, AppState>,
    settingsConfig: Value,
) -> Result<(), String> {
    let provider_context = codex_provider_classification_context(appState.db.as_ref())
        .map_err(|error| error.to_string())?;
    validate_codex_subagent_v2_candidate(&settingsConfig, Some(&provider_context), true)
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn export_codex_reasoning_provider(
    appState: State<'_, AppState>,
    providerId: String,
    #[allow(dead_code)] _redacted: Option<bool>,
) -> Result<CodexReasoningExportResponse, String> {
    let provider = codex_provider_for_readonly(appState.inner(), &providerId)?;
    // 即使调用方不传 --redacted，也只返回 allowlist 投影；绝不回读或输出凭据。
    Ok(build_codex_reasoning_export(&provider))
}

fn cli_flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

fn cli_required_flag(args: &[String], flag: &str) -> Result<String, String> {
    cli_flag_value(args, flag)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing_required_argument: {flag}"))
}

/// P4：`ccsm reasoning` 的只读 JSON transport。
///
/// 该入口只使用 `Database::init_readonly`，因此不会触发应用启动迁移、live 投影、
/// Provider 切换或任何配置写入。写入型 `detect/plan/apply/reset` 保留给 P5。
pub fn run_reasoning_cli(args: &[String]) -> Result<Value, String> {
    if args.first().map(String::as_str) != Some("reasoning") {
        return Err("invalid_command: expected `reasoning`".into());
    }
    let command = args.get(1).map(String::as_str).ok_or_else(|| {
        "missing_command: expected list, inspect, validate, or export".to_string()
    })?;
    if args.iter().any(|arg| arg == "--human") {
        return Err("unsupported_output: only versioned JSON output is supported".into());
    }
    if let Some(output) = cli_flag_value(args, "--output") {
        if output != "json" {
            return Err("unsupported_output: --output must be json".into());
        }
    }
    if matches!(command, "detect" | "plan" | "apply" | "reset") {
        return Err("read_only_boundary: detect/plan/apply/reset are reserved for P5".into());
    }

    let db = std::sync::Arc::new(
        crate::database::Database::init_readonly().map_err(|error| error.to_string())?,
    );
    let state = crate::store::AppState::new(db);
    let providers =
        ProviderService::list(&state, AppType::Codex).map_err(|error| error.to_string())?;

    match command {
        "list" => serde_json::to_value(CodexReasoningListResponse {
            schema_version: 1,
            request_id: reasoning_request_id(),
            providers: providers
                .values()
                .filter(|provider| {
                    cli_flag_value(args, "--provider").is_none_or(|id| id.trim() == provider.id)
                })
                .map(build_codex_reasoning_provider_list)
                .collect(),
            diagnostics: Vec::new(),
        })
        .map_err(|error| format!("serialize_error: {error}")),
        "inspect" => {
            let provider_id = cli_required_flag(args, "--provider")?;
            let model = cli_required_flag(args, "--model")?;
            let provider = providers
                .get(&provider_id)
                .ok_or_else(|| format!("provider_not_found: {provider_id}"))?;
            serde_json::to_value(build_codex_reasoning_inspect(provider, &model))
                .map_err(|error| format!("serialize_error: {error}"))
        }
        "validate" => {
            let provider_id = cli_required_flag(args, "--provider")?;
            let provider = providers
                .get(&provider_id)
                .ok_or_else(|| format!("provider_not_found: {provider_id}"))?;
            serde_json::to_value(build_codex_reasoning_validation(provider))
                .map_err(|error| format!("serialize_error: {error}"))
        }
        "export" => {
            let provider_id = cli_required_flag(args, "--provider")?;
            let provider = providers
                .get(&provider_id)
                .ok_or_else(|| format!("provider_not_found: {provider_id}"))?;
            serde_json::to_value(build_codex_reasoning_export(provider))
                .map_err(|error| format!("serialize_error: {error}"))
        }
        _ => Err(format!(
            "unknown_command: unsupported reasoning command `{command}`"
        )),
    }
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn get_codex_subagent_profile_statuses(
    appState: State<'_, crate::store::AppState>,
    settingsConfig: Value,
) -> Result<CodexSubagentProfileStatuses, String> {
    get_codex_subagent_profile_statuses_from_db(appState.db.as_ref(), settingsConfig)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentProfilePreview {
    provider_kind: SubagentProviderKind,
    requested_role_name: String,
    effective_role_name: String,
    editable_description: String,
    description: String,
    editable_developer_instructions: String,
    developer_instructions: String,
    nickname_candidates: Vec<String>,
    model: String,
    model_provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_reasoning_effort: Option<crate::codex_subagent_profiles::ModelReasoningEffort>,
    reasoning_policy: SubagentReasoningRuntimePolicy,
    reasoning_capability: ResolvedSubagentReasoningCapability,
    model_context_window: u64,
    toml_preview: String,
    warnings: Vec<String>,
}

#[tauri::command]
#[allow(non_snake_case)]
pub fn preview_codex_subagent_profile(
    appState: State<'_, crate::store::AppState>,
    settingsConfig: Value,
    model: String,
    profile: CodexSubagentProfileConfig,
) -> Result<CodexSubagentProfilePreview, String> {
    let provider_context = codex_provider_classification_context(appState.db.as_ref())
        .map_err(|error| format!("Unable to load Codex provider records: {error}"))?;
    preview_codex_subagent_profile_with_context(
        settingsConfig,
        model,
        profile,
        Some(&provider_context),
    )
}

fn preview_codex_subagent_profile_with_context(
    mut settings_config: Value,
    model: String,
    mut profile: CodexSubagentProfileConfig,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<CodexSubagentProfilePreview, String> {
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("The requested model must be nonempty".to_string());
    }
    let profile_model = profile.model.trim();
    if profile_model.is_empty() {
        return Err("The profile model must be nonempty".to_string());
    }
    if profile_model != model {
        return Err("Profile model does not match the requested model".to_string());
    }
    profile.model = model.clone();
    let profile_key = normalize_profile_key(&model);
    let mut warnings = Vec::new();
    if !profile.enabled {
        warnings.push("profile_disabled".to_string());
        profile.enabled = true;
    }
    if profile.input_modalities.is_none() {
        profile.input_modalities = codex_catalog_model_specs(&settings_config, "")
            .iter()
            .find(|spec| deepseek_role_models_match(&spec.model, &model))
            .and_then(codex_subagent_profile_input_modalities)
            .map(|modalities| {
                modalities
                    .iter()
                    .filter_map(|value| match value.as_str() {
                        "text" => Some(SubagentInputModality::Text),
                        "image" => Some(SubagentInputModality::Image),
                        _ => None,
                    })
                    .collect()
            });
    }
    let reasoning_policy = profile.reasoning.policy;
    let profile = serde_json::to_value(profile)
        .map_err(|error| format!("Invalid subagentV2 profile config: {error}"))?;
    let routing = settings_config
        .get_mut("codexRouting")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "settingsConfig.codexRouting must be an object".to_string())?;
    let subagent_v2 = routing
        .get_mut("subagentV2")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "settingsConfig.codexRouting.subagentV2 must be an object".to_string())?;
    let profiles = subagent_v2
        .get_mut("profiles")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            "settingsConfig.codexRouting.subagentV2.profiles must be an object".to_string()
        })?;
    profiles.insert(profile_key.clone(), profile);

    let specs = codex_catalog_model_specs(&settings_config, "");
    let spec = specs
        .iter()
        .find(|spec| deepseek_role_models_match(&spec.model, &model))
        .ok_or_else(|| format!("Profile model is not routable: {model}"))?;
    let reasoning_capability =
        crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
            spec.reasoning.as_ref(),
        );
    let compilation = compile_configured_codex_subagent_roles(
        &settings_config,
        &specs,
        CodexSubagentVersion::V2,
        provider_context,
    )
    .map_err(|error| format!("Unable to compile profile preview: {error}"))?
    .ok_or_else(|| "The selected profile is missing".to_string())?;
    let classification = compilation
        .route_classifications
        .get(&spec.model.to_ascii_lowercase())
        .cloned()
        .ok_or_else(|| format!("Profile model is not routable: {model}"))?;
    if let Some(warning) = classification.warning {
        warnings.push(warning.to_string());
    }
    let provider_kind = classification.provider_kind;
    let role = compilation
        .output
        .generated_roles
        .into_iter()
        .find(|role| {
            normalize_profile_key(&role.model) == profile_key
                || deepseek_role_models_match(&role.model, &model)
        })
        .ok_or_else(|| "Profile did not produce a preview role".to_string())?;
    let toml_preview = render_generated_role_toml(&role, CC_SWITCH_MANAGED_AGENT_MARKER)
        .map_err(|error| format!("Unable to render profile preview: {error:?}"))?;
    for warning in &role.warnings {
        push_unique_warning(&mut warnings, warning);
    }
    Ok(CodexSubagentProfilePreview {
        provider_kind,
        requested_role_name: role.requested_role_name,
        effective_role_name: role.effective_role_name,
        editable_description: role.editable_description,
        description: role.description,
        editable_developer_instructions: role.editable_developer_instructions,
        developer_instructions: role.developer_instructions,
        nickname_candidates: role.nickname_candidates,
        model,
        model_provider: role.model_provider,
        model_reasoning_effort: role.effort,
        reasoning_policy,
        reasoning_capability,
        model_context_window: role.context_window,
        toml_preview,
        warnings,
    })
}

#[cfg(test)]
fn sync_codex_managed_agent_files_with_settings(
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<(), AppError> {
    publish_codex_managed_agent_files(specs, version, settings, provider_context, &mut Vec::new())
}

fn publish_codex_managed_agent_files(
    specs: &[CodexCatalogModelSpec],
    version: CodexSubagentVersion,
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    changes: &mut Vec<CodexRoleFileChange>,
) -> Result<(), AppError> {
    let Some(compilation) =
        compile_configured_codex_subagent_roles(settings, specs, version, provider_context)?
    else {
        return sync_codex_managed_agent_files_with_optional_settings(
            specs,
            version,
            codex_subagent_reasoning_effort_override(settings).map(|_| settings),
            changes,
        );
    };
    let agents_dir = get_codex_agents_dir();
    fs::create_dir_all(&agents_dir).map_err(|error| AppError::io(&agents_dir, error))?;
    let mut desired_paths = HashSet::new();
    for role in compilation.output.generated_roles {
        let path = agents_dir.join(format!("{}.toml", role.effective_role_name));
        desired_paths.insert(path.clone());
        let rendered =
            render_generated_role_toml(&role, CC_SWITCH_MANAGED_AGENT_MARKER).map_err(|error| {
                AppError::Message(format!("Unable to render Codex subagent role: {error:?}"))
            })?;
        write_codex_managed_agent_file_if_changed(&path, rendered, None, changes)?;
    }
    prune_stale_codex_managed_agent_files(&agents_dir, &desired_paths, changes)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagentRoleFileVerification {
    pub profile_key: String,
    pub path: String,
    pub exists: bool,
    pub content_matches: bool,
}

/// Recompile configured V2 profiles or current legacy catalog roles and compare
/// every expected managed role against the bytes in `~/.codex/agents`.
/// V1 deliberately has no managed role files; its parent guidance is verified separately.
pub(crate) fn verify_codex_subagent_role_files(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<Vec<CodexSubagentRoleFileVerification>, AppError> {
    let specs = codex_catalog_model_specs(settings, "");
    verify_codex_subagent_role_files_with_specs(settings, provider_context, &specs)
}

fn verify_codex_subagent_role_files_with_specs(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    specs: &[CodexCatalogModelSpec],
) -> Result<Vec<CodexSubagentRoleFileVerification>, AppError> {
    let Some(compilation) = compile_configured_codex_subagent_roles(
        settings,
        specs,
        codex_subagent_version(settings),
        provider_context,
    )?
    else {
        if codex_subagent_version(settings) == CodexSubagentVersion::V1 {
            return Ok(Vec::new());
        }
        return inspect_legacy_codex_managed_agent_roles(specs, &get_codex_agents_dir())
            .into_iter()
            .map(|role| {
                let expected = render_codex_managed_agent_toml_with_effort(
                    &role.effective_role_name,
                    role.spec,
                    codex_subagent_legacy_reasoning_effort(settings, role.spec),
                );
                let actual = fs::read_to_string(&role.path).ok();
                Ok(CodexSubagentRoleFileVerification {
                    profile_key: normalize_profile_key(&role.spec.model),
                    path: absolute_codex_role_path(&role.path)?,
                    exists: actual.is_some(),
                    content_matches: actual.as_deref() == Some(expected.as_str()),
                })
            })
            .collect();
    };
    let agents_dir = get_codex_agents_dir();
    let mut generated_roles = compilation.output.generated_roles.into_iter();
    let mut verification = Vec::new();
    for (entry, status) in compilation
        .persisted
        .profiles
        .iter()
        .zip(compilation.output.profile_statuses.iter())
    {
        if status.status != SubagentProfileStatusCode::Routable {
            continue;
        }
        let ParsedProfileEntry::Valid(profile) = entry else {
            return Err(AppError::Message(
                "Routable Codex subagent status has no valid profile".to_string(),
            ));
        };
        let role = generated_roles.next().ok_or_else(|| {
            AppError::Message(
                "Codex subagent compiler omitted a role during write verification".to_string(),
            )
        })?;
        let path = agents_dir.join(format!("{}.toml", role.effective_role_name));
        let expected =
            render_generated_role_toml(&role, CC_SWITCH_MANAGED_AGENT_MARKER).map_err(|error| {
                AppError::Message(format!(
                    "Unable to render Codex subagent role during verification: {error:?}"
                ))
            })?;
        let actual = fs::read_to_string(&path).ok();
        verification.push(CodexSubagentRoleFileVerification {
            profile_key: profile.key.clone(),
            path: absolute_codex_role_path(&path)?,
            exists: actual.is_some(),
            content_matches: actual.as_deref() == Some(expected.as_str()),
        });
    }
    if generated_roles.next().is_some() {
        return Err(AppError::Message(
            "Codex subagent compiler returned extra roles during write verification".to_string(),
        ));
    }
    Ok(verification)
}

/// 删除已经不属于当前可路由模型目录的 CCSwitchMulti 托管 agent 文件。
///
/// 只清理带托管标记的文件，用户手写 role、旧版未标记文件和其它扩展 agent 都保留。
fn prune_stale_codex_managed_agent_files(
    agents_dir: &Path,
    desired_paths: &HashSet<PathBuf>,
    changes: &mut Vec<CodexRoleFileChange>,
) -> Result<(), AppError> {
    if !agents_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(agents_dir).map_err(|e| AppError::io(agents_dir, e))? {
        let entry = entry.map_err(|e| AppError::io(agents_dir, e))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml")
            || desired_paths.contains(&path)
        {
            continue;
        }
        let CodexRoleFile::Regular(before) = read_codex_role_file(&path) else {
            continue;
        };
        if !codex_agent_content_is_cc_switch_managed(&path, &before) {
            continue;
        }
        delete_file(&path)?;
        changes.push(CodexRoleFileChange {
            path,
            before: Some(before),
            after: None,
        });
    }
    Ok(())
}

fn codex_model_catalog_path_is_cc_switch_owned(path: &str) -> bool {
    Path::new(path).file_name().and_then(|name| name.to_str())
        == Some(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
}

fn codex_catalog_revision_in_document(doc: &DocumentMut) -> Option<&str> {
    let pointer = doc.get("model_catalog_json")?.as_value()?;
    if !codex_model_catalog_path_is_cc_switch_owned(pointer.as_str()?) {
        return None;
    }
    Some(
        pointer
            .decor()
            .suffix()?
            .as_str()?
            .trim_start()
            .strip_prefix(CODEX_CATALOG_REVISION_COMMENT)?
            .trim(),
    )
}

fn codex_empty_catalog_revision_in_text(config_text: &str) -> Option<String> {
    config_text.lines().find_map(|line| {
        line.trim_start()
            .strip_prefix(CODEX_EMPTY_CATALOG_REVISION_COMMENT)
            .map(str::trim)
            .filter(|revision| !revision.is_empty())
            .map(ToString::to_string)
    })
}

/// Return the CCSwitch-owned revision marker used when Codex's native
/// `model_catalog_json` pointer is intentionally omitted for an empty
/// canonical catalog. The marker is kept outside the TOML document so
/// current Codex clients do not reject an empty native catalog payload.
pub(crate) fn codex_empty_catalog_revision_from_config(config_text: &str) -> Option<String> {
    codex_empty_catalog_revision_in_text(config_text)
}

fn codex_empty_catalog_revision_is_valid(revision: &str) -> bool {
    revision.strip_prefix("sha256-").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(crate) fn codex_empty_catalog_marker_is_valid(config_text: &str) -> bool {
    codex_empty_catalog_revision_from_config(config_text)
        .as_deref()
        .is_some_and(codex_empty_catalog_revision_is_valid)
}

fn replace_codex_empty_catalog_revision_marker(
    config_text: &str,
    revision: Option<&str>,
) -> String {
    let mut output = config_text
        .lines()
        .filter(|line| {
            !line
                .trim_start()
                .starts_with(CODEX_EMPTY_CATALOG_REVISION_COMMENT)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(revision) = revision.filter(|revision| !revision.trim().is_empty()) {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(CODEX_EMPTY_CATALOG_REVISION_COMMENT);
        output.push(' ');
        output.push_str(revision.trim());
        output.push('\n');
    } else if config_text.ends_with('\n') && !output.is_empty() {
        output.push('\n');
    }
    output
}

/// Copy the managed empty-catalog marker while preserving all unrelated TOML
/// comments and formatting. This marker is deliberately not a TOML key.
pub(crate) fn copy_codex_empty_catalog_revision(target: &mut DocumentMut, expected: &DocumentMut) {
    let expected_text = expected.to_string();
    let target_text = target.to_string();
    let revision = codex_empty_catalog_revision_in_text(&expected_text);
    let updated = replace_codex_empty_catalog_revision_marker(&target_text, revision.as_deref());
    if let Ok(parsed) = updated.parse::<DocumentMut>() {
        *target = parsed;
    }
}

fn synchronize_codex_empty_catalog_revision_marker(target: &mut DocumentMut, source: &DocumentMut) {
    let source_text = source.to_string();
    let target_text = target.to_string();
    let revision = codex_empty_catalog_revision_in_text(&source_text);
    let updated = replace_codex_empty_catalog_revision_marker(&target_text, revision.as_deref());
    if let Ok(parsed) = updated.parse::<DocumentMut>() {
        *target = parsed;
    }
}

fn bind_codex_catalog_revision(catalog: &mut Value, logical_provider: Option<&str>) -> String {
    use sha2::{Digest, Sha256};

    if let Some(object) = catalog.as_object_mut() {
        object.remove(CODEX_CATALOG_REVISION_FIELD);
    }
    // Persisted cache objects have sorted keys, while model array order
    // determines picker order and must participate in the revision.
    catalog.sort_all_objects();
    let mut hash = Sha256::new();
    hash.update(b"ccswitch-model-catalog-v1\0");
    hash.update(logical_provider.unwrap_or_default().as_bytes());
    hash.update(b"\0");
    // The JSON contains the finalized model rows and public projection metadata.
    // Provider credentials and source config text are deliberately outside the digest.
    hash.update(serde_json::to_vec(catalog).expect("catalog Value is serializable"));
    let revision = format!("sha256-{}", hex::encode(hash.finalize()));
    catalog[CODEX_CATALOG_REVISION_FIELD] = json!(&revision);
    revision
}

fn codex_catalog_router_id(settings: &Value) -> Option<&str> {
    settings
        .pointer("/codexRoutingProjection/routerProviderId")
        .and_then(Value::as_str)
}

pub(crate) fn codex_model_catalog_revision_from_config(config_text: &str) -> Option<String> {
    let document = config_text.parse::<DocumentMut>().ok();
    document
        .as_ref()
        .and_then(codex_catalog_revision_in_document)
        .map(str::to_string)
        .or_else(|| codex_empty_catalog_revision_in_text(config_text))
}

pub(crate) fn codex_model_catalog_matches_live_snapshot(
    catalog: &Value,
    model_provider: Option<&str>,
    config_revision: Option<&str>,
    allow_legacy_unbound_provider: bool,
) -> bool {
    let expected_provider = model_provider.unwrap_or(CODEX_OPENAI_MODEL_PROVIDER_ID);
    let observed_provider = catalog.get("ccSwitchModelProvider");
    let provider_matches = observed_provider
        .and_then(Value::as_str)
        .is_some_and(|provider| provider.trim() == expected_provider);
    let observed_revision = catalog.get(CODEX_CATALOG_REVISION_FIELD);
    match config_revision {
        Some(revision) => {
            provider_matches
                && revision.strip_prefix("sha256-").is_some_and(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
                && observed_revision.and_then(Value::as_str) == Some(revision)
        }
        None => {
            observed_revision.is_none()
                && (provider_matches
                    || (allow_legacy_unbound_provider && observed_provider.is_none()))
        }
    }
}

/// 返回 Codex 官方模型缓存路径；custom provider 热切时会从这里读取候选模型。
pub(crate) fn get_codex_models_cache_path() -> PathBuf {
    get_codex_config_dir().join(CODEX_MODELS_CACHE_FILENAME)
}

/// 返回 CC Switch 接管前的模型缓存备份路径，用于退出 MultiRouter 时恢复官方缓存。
fn get_codex_models_cache_backup_path() -> PathBuf {
    get_codex_config_dir().join(CODEX_MODELS_CACHE_BACKUP_FILENAME)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LegacyCodexCatalogRevisions {
    config: FileRevision,
    catalog: FileRevision,
    official_models: OfficialModelsRevision,
    agents: Vec<(PathBuf, FileRevision)>,
}

pub(crate) fn legacy_codex_catalog_revisions() -> Option<LegacyCodexCatalogRevisions> {
    let config = FileRevision::read(&get_codex_config_path())?;
    let catalog = FileRevision::read(&get_codex_model_catalog_path())?;
    let official_models = official_models_source_revision(&OfficialModelsPaths::current())?;
    let mut agents = Vec::new();
    match fs::read_dir(get_codex_agents_dir()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.ok()?;
                let path = entry.path();
                // Unmanaged role files participate in managed role name selection.
                if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
                    let revision = FileRevision::read(&path)?;
                    agents.push((path, revision));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    agents.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Some(LegacyCodexCatalogRevisions {
        config,
        catalog,
        official_models,
        agents,
    })
}

/// 判断当前模型缓存是否由 CC Switch 写入，避免误删用户或 Codex 官方自己的缓存。
fn codex_models_cache_is_cc_switch_owned(cache: &Value) -> bool {
    cache.get("etag").and_then(|etag| etag.as_str()) == Some(CC_SWITCH_CODEX_MODELS_CACHE_ETAG)
}

fn codex_models_cache_client_version(cache: &Value) -> Option<&str> {
    cache
        .get("client_version")
        .and_then(Value::as_str)
        .filter(|version| !version.trim().is_empty())
}

fn official_models_backup_client_version(backup: &Value) -> Option<&str> {
    if codex_models_cache_is_cc_switch_owned(backup) {
        return None;
    }
    codex_models_cache_client_version(backup)
}

/// 读取可选 JSON 文件；文件不存在不是错误，解析失败才向上返回。
fn read_json_file_if_exists(path: &Path) -> Result<Option<Value>, AppError> {
    if !path.exists() {
        return Ok(None);
    }

    read_json_file(path).map(Some)
}

/// 生成 Codex models_cache 需要的 UTC 时间戳，保留纳秒格式以匹配官方缓存结构。
fn current_utc_rfc3339_nanos() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// 提取 Codex 模型条目的稳定标识，兼容官方缓存和 CCSM 目录使用的不同字段名。
///
/// 字段优先级遵循 Codex 官方缓存最常见的 `slug`，再回退到路由目录常见的
/// `model` 和兼容性字段 `id`。仅对比较键做小写归一化，不改写最终输出中的原值。
fn codex_model_stable_id(model: &Value) -> Option<String> {
    ["slug", "model", "id"].iter().find_map(|field| {
        model
            .get(*field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
    })
}

/// 合并同一模型的官方元数据和 CCSM 路由表示。
///
/// 路由字段继续覆盖模型标识、显式上下文和路由能力；官方模型已有的协议、工具、
/// 展示和推理元数据保持权威，避免通用模板把新版模型降级成旧 transport。
fn merge_codex_model_entry_with_reasoning_authority(
    official: Option<&Value>,
    routed: &Value,
    reasoning_authoritative: bool,
    summary_authoritative: bool,
) -> Value {
    let (Some(official_object), Some(routed_object)) =
        (official.and_then(Value::as_object), routed.as_object())
    else {
        return routed.clone();
    };

    let mut merged = official_object.clone();
    // Only the current resolved capability can publish a CCSM Boolean control.
    merged.remove("ccSwitchReasoningControl");
    if reasoning_authoritative {
        for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS
            .into_iter()
            .chain(CODEX_PICKER_REASONING_LEVEL_FIELDS)
        {
            merged.remove(field);
        }
    }
    if summary_authoritative {
        // A public alias may match a cached slug for a different transport.
        // Only the compiled row or the current template owns these fields.
        for field in REASONING_SUMMARY_PICKER_FIELDS.into_iter().flatten() {
            merged.remove(field);
        }
    }
    for (field, value) in routed_object {
        if !reasoning_authoritative && codex_official_picker_metadata_field(official_object, field)
        {
            continue;
        }
        merged.insert(field.clone(), value.clone());
    }
    if !reasoning_authoritative {
        project_official_picker_metadata_aliases(&mut merged, official_object);
    }
    project_codex_picker_reasoning_aliases(&mut merged);
    Value::Object(merged)
}

/// 判断同 slug 官方模型中已经存在、必须保持权威的元数据字段。
///
/// 目录模板来自某一个参考模型，不能覆盖同 slug 官方条目里已经存在的字段。
/// `use_responses_lite`、`multi_agent_version`、`tool_mode` 这类字段会直接改变
/// Codex 发给后端的工具结构；把 GPT-5.6 的 Lite 能力覆盖成旧模板的 `false`
/// 会使 `collaboration.spawn_agent` 以错误 schema 发出并被后端拒绝。
fn codex_official_picker_metadata_field(
    official: &serde_json::Map<String, Value>,
    field: &str,
) -> bool {
    let official_has_any =
        |fields: &[&str]| fields.iter().any(|field| official.contains_key(*field));
    match field {
        // CCSM 路由目录拥有这些字段：模型别名、显式窗口与路由可见性。
        "slug"
        | "model"
        | "id"
        | "context_window"
        | "max_context_window"
        | "contextWindow"
        | "is_default"
        | "isDefault"
        | "priority"
        | "visibility"
        | "show_in_picker"
        | "showInPicker"
        | "hidden"
        | "supports_parallel_tool_calls"
        | "supportsParallelToolCalls"
        | "base_instructions"
        | "baseInstructions"
        | "ccSwitchReasoningControl" => false,
        // 对同 slug 的官方 GPT，图片能力必须来自接管前官方 catalog。路由
        // catalog 往往是 NativeResponses text-only 模板的产物；允许它覆盖会把
        // 官方模型错误降级，令 Desktop 在请求送达代理前就拒绝图片输入。
        "input_modalities"
        | "inputModalities"
        | "supports_image_detail_original"
        | "supportsImageDetailOriginal"
        | "web_search_tool_type"
        | "webSearchToolType" => official_has_any(&[
            "input_modalities",
            "inputModalities",
            "supports_image_detail_original",
            "supportsImageDetailOriginal",
        ]),
        "display_name" | "displayName" | "description" => {
            official_has_any(&["display_name", "displayName"])
        }
        field if CODEX_PICKER_DEFAULT_REASONING_FIELDS.contains(&field) => {
            declared_codex_picker_default_reasoning_effort(official).is_some()
        }
        field if CODEX_PICKER_REASONING_LEVEL_FIELDS.contains(&field) => {
            codex_picker_reasoning_levels(official).is_some()
        }
        "additional_speed_tiers" | "additionalSpeedTiers" => {
            official_has_any(&["additional_speed_tiers", "additionalSpeedTiers"])
        }
        "service_tiers" | "serviceTiers" => official_has_any(&["service_tiers", "serviceTiers"]),
        "default_service_tier" | "defaultServiceTier" => {
            official_has_any(&["default_service_tier", "defaultServiceTier"])
        }
        "supports_reasoning_summaries" | "supportsReasoningSummaries" => {
            official_has_any(&["supports_reasoning_summaries", "supportsReasoningSummaries"])
        }
        "default_reasoning_summary" | "defaultReasoningSummary" => {
            official_has_any(&["default_reasoning_summary", "defaultReasoningSummary"])
        }
        "reasoning_summary_format" | "reasoningSummaryFormat" => {
            official_has_any(&["reasoning_summary_format", "reasoningSummaryFormat"])
        }
        "support_verbosity" | "supportVerbosity" => {
            official_has_any(&["support_verbosity", "supportVerbosity"])
        }
        "default_verbosity" | "defaultVerbosity" => {
            official_has_any(&["default_verbosity", "defaultVerbosity"])
        }
        // Any other field already supplied for this exact official slug is
        // protocol/model metadata owned by Codex, not by the routing template.
        _ => official.contains_key(field),
    }
}

/// 把官方 snake_case picker 元数据同步成 Desktop renderer 使用的 camelCase 别名。
fn project_official_picker_metadata_aliases(
    merged: &mut serde_json::Map<String, Value>,
    official: &serde_json::Map<String, Value>,
) {
    if let Some(value) = official.get("display_name").cloned() {
        merged.insert("displayName".to_string(), value);
    }
    for (snake_case, camel_case) in [
        ("additional_speed_tiers", "additionalSpeedTiers"),
        ("service_tiers", "serviceTiers"),
        ("default_service_tier", "defaultServiceTier"),
        ("supports_reasoning_summaries", "supportsReasoningSummaries"),
        ("default_reasoning_summary", "defaultReasoningSummary"),
        ("reasoning_summary_format", "reasoningSummaryFormat"),
        ("support_verbosity", "supportVerbosity"),
        ("default_verbosity", "defaultVerbosity"),
    ] {
        if let Some(value) = official.get(snake_case).cloned() {
            merged.insert(camel_case.to_string(), value);
        }
    }
}

/// 合并 CCSM 路由模型和同 slug 官方元数据，并以稳定标识去重。
///
/// 输出严格以已路由模型为边界；官方缓存只提供同 slug 元数据，不能把未勾选的
/// 官方独有模型重新追加到 MultiRouter 目录。
#[cfg(test)]
fn merge_codex_models(official_models: &[Value], routed_models: &[Value]) -> Vec<Value> {
    merge_codex_models_with_reasoning_authority(
        official_models,
        routed_models,
        &HashSet::new(),
        false,
    )
}

fn merge_codex_models_with_reasoning_authority(
    official_models: &[Value],
    routed_models: &[Value],
    reasoning_authoritative_ids: &HashSet<String>,
    compiled_summary_is_authoritative: bool,
) -> Vec<Value> {
    let mut official_by_id = HashMap::new();
    for model in official_models {
        if let Some(model_id) = codex_model_stable_id(model) {
            official_by_id.entry(model_id).or_insert(model);
        }
    }

    let mut seen_ids = HashSet::new();
    let mut merged_models = Vec::with_capacity(routed_models.len());
    for routed_model in routed_models {
        let routed_id = codex_model_stable_id(routed_model);
        if routed_id
            .as_ref()
            .is_some_and(|model_id| !seen_ids.insert(model_id.clone()))
        {
            continue;
        }
        let official_model = routed_id
            .as_ref()
            .and_then(|model_id| official_by_id.get(model_id).copied());
        let reasoning_authoritative = routed_id
            .as_ref()
            .is_some_and(|model_id| reasoning_authoritative_ids.contains(model_id));
        merged_models.push(merge_codex_model_entry_with_reasoning_authority(
            official_model,
            routed_model,
            reasoning_authoritative,
            compiled_summary_is_authoritative && reasoning_authoritative,
        ));
    }
    merged_models
}

/// 用接管前官方缓存补齐生成 catalog 的同 slug 模型元数据。
fn enrich_codex_catalog_with_official_metadata_and_authority(
    catalog: &Value,
    reasoning_authoritative_ids: &HashSet<String>,
    compiled_summary_is_authoritative: bool,
) -> Result<Value, AppError> {
    let Some(routed_models) = catalog.get("models").and_then(Value::as_array) else {
        return Ok(catalog.clone());
    };
    let official_models = codex_official_models_snapshot().unwrap_or_default();

    let mut enriched = catalog.clone();
    if let Some(object) = enriched.as_object_mut() {
        object.insert(
            "models".to_string(),
            Value::Array(merge_codex_models_with_reasoning_authority(
                &official_models,
                routed_models,
                reasoning_authoritative_ids,
                compiled_summary_is_authoritative,
            )),
        );
    }
    Ok(enriched)
}

/// 将 CC Switch 生成的路由模型目录与 Codex 官方缓存合并后同步。
///
/// 这个函数解决运行中的 Codex 热切到 custom MultiRouter 后候选模型不刷新的问题：
/// custom provider 不会主动请求 `/models`，但会接受 fresh `models_cache.json`。
#[cfg(test)]
fn sync_codex_models_cache_with_cc_switch_catalog(catalog: &Value) -> Result<(), AppError> {
    sync_codex_models_cache_with_cc_switch_catalog_and_authority(catalog, &HashSet::new())
}

fn projected_codex_models_cache_entries(
    catalog: &Value,
    official_models: &[Value],
    reasoning_authoritative_ids: &HashSet<String>,
) -> Option<Vec<Value>> {
    let models = catalog.get("models")?.as_array()?;
    let mut merged_models = merge_codex_models_with_reasoning_authority(
        official_models,
        models,
        reasoning_authoritative_ids,
        false,
    );
    // The merge above keeps the first normalized public identity. Presentation
    // and transport overlays must use that same owner, not HashMap::collect's
    // last duplicate, or a cache row becomes a hybrid of conflicting models.
    let mut routed_models_by_id = HashMap::new();
    for model in models {
        if let Some(model_id) = codex_model_stable_id(model) {
            routed_models_by_id.entry(model_id).or_insert(model);
        }
    }
    for merged_model in &mut merged_models {
        let Some(model_id) = codex_model_stable_id(merged_model) else {
            continue;
        };
        let Some(routed_model) = routed_models_by_id.get(&model_id) else {
            continue;
        };
        let Some(merged_object) = merged_model.as_object_mut() else {
            continue;
        };
        // Final cache projection must not reintroduce presentation or transport
        // metadata from the pre-takeover official snapshot.
        let mut projected_fields = vec!["multi_agent_version", "multiAgentVersion"];
        if catalog
            .get("ccSwitchRoutingDependencyFingerprint")
            .is_some()
        {
            projected_fields.extend(["display_name", "displayName", "description"]);
        }
        for field in projected_fields {
            if let Some(value) = routed_model.get(field).cloned() {
                merged_object.insert(field.to_string(), value);
            }
        }
        // Preserve the finalized reasoning capabilities and summary metadata
        // when refreshing the published catalog from the official cache.
        if catalog.get("ccSwitchModelProvider").is_some() {
            for field in CODEX_PICKER_REASONING_LEVEL_FIELDS
                .into_iter()
                .chain(CODEX_PICKER_DEFAULT_REASONING_FIELDS)
                .chain(REASONING_SUMMARY_PICKER_FIELDS.into_iter().flatten())
            {
                if let Some(value) = routed_model.get(field) {
                    merged_object.insert(field.to_string(), value.clone());
                } else {
                    merged_object.remove(field);
                }
            }
        }
    }
    Some(merged_models)
}

fn sync_codex_models_cache_with_cc_switch_catalog_and_authority(
    catalog: &Value,
    reasoning_authoritative_ids: &HashSet<String>,
) -> Result<(), AppError> {
    if catalog.get("models").and_then(Value::as_array).is_none() {
        return Ok(());
    }

    let cache_path = get_codex_models_cache_path();
    let backup_path = get_codex_models_cache_backup_path();
    let existing_cache = read_json_file_if_exists(&cache_path)?;
    let cache_owned = existing_cache
        .as_ref()
        .is_some_and(codex_models_cache_is_cc_switch_owned);
    let backup = if cache_owned || existing_cache.is_none() {
        read_json_file_if_exists(&backup_path)?
    } else {
        None
    };
    let client_version = existing_cache
        .as_ref()
        .and_then(codex_models_cache_client_version)
        .or_else(|| {
            backup
                .as_ref()
                .and_then(official_models_backup_client_version)
        })
        .map(ToString::to_string);

    // Codex 0.140+ 的 custom provider 不会主动请求 /models，只会读取新鲜 cache。
    // 因此这里复用已有 client_version 写入同格式 cache，让模型菜单立刻看到
    // cc-switch 生成的完整 catalog，同时用 etag 标记所有权便于恢复 official。
    let Some(client_version) = client_version else {
        if !cache_owned {
            return Ok(());
        }
        // Keep trusted official metadata in use even when the runtime has never
        // recorded a client version. The TOML catalog remains the live projection.
        return match backup.filter(|backup| !codex_models_cache_is_cc_switch_owned(backup)) {
            Some(backup) => {
                copy_codex_models_cache_with_instruction_sources(&backup_path, &cache_path, backup)
            }
            None => delete_file(&cache_path),
        };
    };

    // 官方同 slug 元数据优先来自接管前 backup；backup 为空时使用 Codex 自带
    // bundled 官方目录，因此新模型不会被旧缓存/空 backup 卡住。
    let official_models = codex_official_models_snapshot().unwrap_or_default();

    let mut cache = if let Some(cache) = existing_cache {
        if cache_owned {
            let backup_needs_rebuild = backup.as_ref().is_none_or(|backup| {
                codex_models_cache_is_cc_switch_owned(backup)
                    || backup
                        .get("models")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty)
                    || backup
                        .get("models")
                        .and_then(Value::as_array)
                        .is_some_and(|models| {
                            models
                                .iter()
                                .any(|model| !codex_catalog_has_instruction_source(model))
                        })
            });
            if backup_needs_rebuild && !official_models.is_empty() {
                let mut restored = backup.unwrap_or_else(|| cache.clone());
                restored["etag"] = Value::Null;
                restored["models"] = Value::Array(official_models.to_vec());
                if let Some(object) = restored.as_object_mut() {
                    object.remove("ccSwitchModelProvider");
                    object.remove("ccSwitchRoutingDependencyFingerprint");
                    object.remove(CODEX_CATALOG_REVISION_FIELD);
                }
                write_json_file(&backup_path, &restored)?;
            }
        } else {
            // Once the live cache becomes CCSM-owned, the resolver reads its
            // official metadata from the backup. Carry the current source across
            // that transition even if a backup from an earlier takeover exists.
            copy_codex_models_cache_with_instruction_sources(
                &cache_path,
                &backup_path,
                cache.clone(),
            )?;
        }
        cache
    } else {
        backup.unwrap_or_else(|| json!({}))
    };

    let merged_models = projected_codex_models_cache_entries(
        catalog,
        &official_models,
        reasoning_authoritative_ids,
    )
    .expect("catalog models array was validated");

    // 以现有缓存对象为底稿还能保留新版 App 可能新增的顶层元数据；这里只覆盖
    // CCSM 必须维护的刷新时间、所有权标记、客户端版本和合并后的模型数组。
    if !cache.is_object() {
        cache = json!({});
    }
    let cache_object = cache
        .as_object_mut()
        .expect("cache was normalized to a JSON object");
    cache_object.insert(
        "fetched_at".to_string(),
        Value::String(current_utc_rfc3339_nanos()),
    );
    cache_object.insert(
        "etag".to_string(),
        Value::String(CC_SWITCH_CODEX_MODELS_CACHE_ETAG.to_string()),
    );
    cache_object.insert("client_version".to_string(), Value::String(client_version));
    cache_object.insert("models".to_string(), Value::Array(merged_models));
    for field in [
        "ccSwitchModelProvider",
        "ccSwitchRoutingDependencyFingerprint",
        CODEX_CATALOG_REVISION_FIELD,
    ] {
        if let Some(value) = catalog.get(field) {
            cache_object.insert(field.to_string(), value.clone());
        } else {
            cache_object.remove(field);
        }
    }
    write_json_file(&cache_path, &cache)
}

fn codex_catalog_cache_publish_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn capture_optional_file(path: &Path) -> Result<Option<Vec<u8>>, AppError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io(path, error)),
    }
}

fn restore_optional_file(path: &Path, snapshot: Option<&[u8]>) -> Result<(), AppError> {
    match snapshot {
        Some(bytes) => atomic_write(path, bytes),
        None if path.exists() => delete_file(path),
        None => Ok(()),
    }
}

fn restore_codex_role_changes(changes: &[CodexRoleFileChange]) -> Vec<String> {
    let mut errors = Vec::new();
    for change in changes.iter().rev() {
        let unchanged = match read_codex_role_file(&change.path) {
            CodexRoleFile::Missing => change.after.is_none(),
            CodexRoleFile::Regular(current) => change.after.as_ref() == Some(&current),
            CodexRoleFile::Other => false,
        };
        if !unchanged {
            errors.push(format!(
                "Codex agent role changed during publication: {}",
                change.path.display()
            ));
            continue;
        }
        if let Err(error) =
            restore_optional_file(&change.path, change.before.as_deref().map(str::as_bytes))
        {
            errors.push(error.to_string());
        }
    }
    errors
}

thread_local! {
    // Force repair wraps the synchronous switch, which also polls any
    // takeover and hot-switch futures on the calling thread.
    static FORCE_REPAIR_ROLE_CHANGES: std::cell::RefCell<Option<Vec<CodexRoleFileChange>>> =
        const { std::cell::RefCell::new(None) };
}

struct CaptureCodexRoleChanges<'a> {
    changes: &'a mut Vec<CodexRoleFileChange>,
    previous: Option<Vec<CodexRoleFileChange>>,
}

impl Drop for CaptureCodexRoleChanges<'_> {
    fn drop(&mut self) {
        let recorded =
            FORCE_REPAIR_ROLE_CHANGES.with(|changes| changes.replace(self.previous.take()));
        self.changes.extend(recorded.unwrap_or_default());
    }
}

/// Exact live inputs and generated outputs for rollback of a force repair.
pub(crate) struct CodexLivePublicationSnapshot {
    config_path: PathBuf,
    config: Option<String>,
    dependents: Vec<(PathBuf, Option<Vec<u8>>)>,
    role_changes: Vec<CodexRoleFileChange>,
}

impl CodexLivePublicationSnapshot {
    pub(crate) fn config_text(&self) -> &str {
        self.config.as_deref().unwrap_or_default()
    }

    pub(crate) fn record_role_changes<T>(&mut self, switch: impl FnOnce() -> T) -> T {
        let _capture = CaptureCodexRoleChanges {
            changes: &mut self.role_changes,
            previous: FORCE_REPAIR_ROLE_CHANGES.with(|changes| changes.replace(Some(Vec::new()))),
        };
        switch()
    }

    pub(crate) fn restore(&self) -> Result<(), AppError> {
        let _live_guard = codex_live_write_lock()
            .lock()
            .map_err(|_| AppError::Config("Codex live config write lock is poisoned".into()))?;
        let _catalog_guard = codex_catalog_cache_publish_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut errors = restore_codex_role_changes(&self.role_changes);
        let files = self
            .dependents
            .iter()
            .map(|(path, bytes)| (path, bytes.as_deref()))
            .chain(std::iter::once((
                &self.config_path,
                self.config.as_deref().map(str::as_bytes),
            )));
        for (path, bytes) in files {
            let restore = capture_optional_file(path).and_then(|current| {
                if current.as_deref() == bytes {
                    return Ok(());
                }
                restore_optional_file(path, bytes)
            });
            if let Err(error) = restore {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        Err(AppError::Message(errors.join("; ")))
    }
}

pub(crate) fn capture_codex_live_publication_snapshot(
) -> Result<CodexLivePublicationSnapshot, AppError> {
    let _live_guard = codex_live_write_lock()
        .lock()
        .map_err(|_| AppError::Config("Codex live config write lock is poisoned".into()))?;
    let _catalog_guard = codex_catalog_cache_publish_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config_path = get_codex_config_path();
    let config = capture_optional_file(&config_path)?
        .map(String::from_utf8)
        .transpose()
        .map_err(|error| {
            AppError::Config(format!("Codex config.toml is not valid UTF-8: {error}"))
        })?;
    let dependents = [
        get_codex_model_catalog_path(),
        get_codex_models_cache_backup_path(),
        get_codex_models_cache_path(),
        get_codex_auth_path(),
        crate::codex_config_consistency::managed_activation_receipt_path(),
    ]
    .into_iter()
    .map(|path| capture_optional_file(&path).map(|snapshot| (path, snapshot)))
    .collect::<Result<_, _>>()?;
    Ok(CodexLivePublicationSnapshot {
        config_path,
        config,
        dependents,
        role_changes: Vec::new(),
    })
}

fn validate_generated_codex_catalog(catalog: &Value) -> Result<(), AppError> {
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AppError::Message("Codex generated model catalog has no models array".to_string())
        })?;
    if let Some(index) = models
        .iter()
        .position(|model| !codex_catalog_has_instruction_source(model))
    {
        return Err(AppError::Message(format!(
            "Codex generated model catalog entry {index} is missing both base_instructions and model_messages.instructions_template"
        )));
    }
    Ok(())
}

type VerifyCatalogPublication<'a> = dyn Fn() -> Result<(), AppError> + 'a;

/// Restore the generated files when the dependent publication fails or the
/// TOML commit must be retried. The live TOML selects the readable revision.
fn publish_codex_catalog_and_models_cache_transactionally<F>(
    catalog_path: &Path,
    catalog: Option<&Value>,
    cache_path: &Path,
    backup_path: &Path,
    verify_before_write: Option<&VerifyCatalogPublication<'_>>,
    publish_dependents: F,
) -> Result<bool, AppError>
where
    F: FnOnce(&mut Vec<CodexRoleFileChange>) -> Result<bool, AppError>,
{
    if let Some(catalog) = catalog {
        validate_generated_codex_catalog(catalog)?;
    }
    let _guard = codex_catalog_cache_publish_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let catalog_before = catalog
        .map(|_| capture_optional_file(catalog_path))
        .transpose()?;
    let cache_before = capture_optional_file(cache_path)?;
    let backup_before = capture_optional_file(backup_path)?;

    if let Some(verify) = verify_before_write {
        verify()?;
    }
    if let Some(catalog) = catalog {
        write_json_file(catalog_path, catalog)?;
        #[cfg(test)]
        CODEX_CATALOG_PUBLICATIONS.with(|count| count.set(count.get() + 1));
    }
    let mut role_changes = Vec::new();
    let result = publish_dependents(&mut role_changes);
    if matches!(&result, Ok(true)) {
        FORCE_REPAIR_ROLE_CHANGES.with(|changes| {
            if let Some(changes) = changes.borrow_mut().as_mut() {
                changes.extend(role_changes);
            }
        });
        return result;
    }
    let mut rollback = restore_codex_role_changes(&role_changes);
    rollback.extend(
        [
            Some((backup_path, backup_before.as_deref())),
            Some((cache_path, cache_before.as_deref())),
            catalog_before
                .as_ref()
                .map(|bytes| (catalog_path, bytes.as_deref())),
        ]
        .into_iter()
        .flatten()
        .filter_map(|(path, snapshot)| restore_optional_file(path, snapshot).err())
        .map(|error| error.to_string()),
    );
    if rollback.is_empty() {
        return result;
    }
    let reason = match result {
        Err(error) => error.to_string(),
        Ok(_) => "config.toml changed before commit".to_string(),
    };
    Err(AppError::Message(format!(
        "Codex catalog projection failed: {reason}; rollback also failed: {}",
        rollback.join("; ")
    )))
}

fn copy_codex_models_cache_with_instruction_sources(
    source: &Path,
    destination: &Path,
    mut cache: Value,
) -> Result<(), AppError> {
    if backfill_codex_cache_instruction_sources(&mut cache) {
        write_json_file(destination, &cache)
    } else {
        let bytes = fs::read(source).map_err(|e| AppError::io(source, e))?;
        atomic_write(destination, &bytes)
    }
}

/// 在退出 MultiRouter 或清空模型目录时恢复 Codex 原始模型缓存。
fn restore_codex_models_cache_if_cc_switch_owned() -> Result<(), AppError> {
    let cache_path = get_codex_models_cache_path();
    let backup_path = get_codex_models_cache_backup_path();
    let Some(cache) = read_json_file_if_exists(&cache_path)? else {
        return Ok(());
    };
    if !codex_models_cache_is_cc_switch_owned(&cache) {
        return Ok(());
    }

    if let Some(backup) = read_json_file_if_exists(&backup_path)? {
        if codex_models_cache_is_cc_switch_owned(&backup) {
            delete_file(&cache_path)?;
            delete_file(&backup_path)?;
            return Ok(());
        }
        copy_codex_models_cache_with_instruction_sources(&backup_path, &cache_path, backup)?;
        delete_file(&backup_path).ok();
    } else {
        delete_file(&cache_path).ok();
    }
    Ok(())
}

/// Generate Codex `model_catalog_json` from provider settings and inject/remove
/// the top-level TOML field that points Codex to the generated file.
#[cfg(test)]
pub(crate) fn prepare_codex_config_text_with_model_catalog_without_provider_context(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
) -> Result<String, AppError> {
    prepare_codex_config_text_with_model_catalog_impl(settings, config_text, profile, None)
}

/// Presentation is applied after official enrichment. Raw provider metadata
/// remains untouched, and selecting a default never creates a supported tier.
fn apply_codex_router_catalog_preferences(catalog: &mut Value, settings: &Value) -> Option<String> {
    settings.pointer("/codexRoutingProjection/dependencyFingerprint")?;
    let source_catalog = read_catalog(settings)?;
    let source_models = source_catalog.get("models")?.as_array()?;
    let style = source_catalog
        .get("displayNameStyle")
        .and_then(Value::as_str)
        .unwrap_or("provider-model");
    let models = catalog.get_mut("models")?.as_array_mut()?;
    for model in models.iter_mut() {
        let Some(id) = codex_model_stable_id(model) else {
            continue;
        };
        let Some(source) = source_models.iter().find(|source| {
            source
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(&id))
        }) else {
            continue;
        };
        let provider = source
            .get("providerName")
            .or_else(|| source.get("provider_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let raw = source
            .get("displayName")
            .or_else(|| source.get("display_name"))
            .and_then(Value::as_str)
            .filter(|label| !label.trim().is_empty())
            .or_else(|| model.get("display_name").and_then(Value::as_str))
            .unwrap_or(&id)
            .trim();
        let compact = compact_codex_router_provider_label(provider);
        let mut display = raw.to_string();
        for prefix in [provider, compact.as_str()] {
            let bracket = format!("[{prefix}]");
            if display
                .get(..bracket.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(&bracket))
            {
                display = display[bracket.len()..].trim_start().to_string();
            }
        }
        let display = match style {
            "model" => display,
            "model-provider" if !compact.is_empty() => format!("{display} · {compact}"),
            _ if !compact.is_empty() => format!("[{compact}] {display}"),
            _ => display,
        };
        if let Some(object) = model.as_object_mut() {
            for field in ["display_name", "displayName", "description"] {
                object.insert(field.to_string(), json!(display));
            }
        }
    }
    let requested = source_catalog
        .get("defaultReasoningEffort")
        .and_then(Value::as_str)?;
    let first = models.first_mut()?;
    let first_id = codex_model_stable_id(first)?;
    let source_model = source_models.iter().find(|source| {
        source
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(&first_id))
    });
    let supported_levels = first.as_object().and_then(codex_picker_reasoning_levels);
    let requested_effort = requested.parse::<CodexReasoningEffort>().ok()?;
    let supported = if requested_effort == CodexReasoningEffort::Ultra {
        if codex_subagent_version(settings).as_str() == "v1" {
            false
        } else {
            source_model
                .and_then(|source| source.get("reasoning"))
                .and_then(|reasoning| {
                    serde_json::from_value::<
                        crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability,
                    >(reasoning.clone())
                    .ok()
                })
                .is_some_and(|capability| {
                    crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                        Some(&capability),
                    )
                    .codex_selectable_efforts
                    .contains(&requested_effort)
                })
        }
    } else {
        supported_levels.is_some_and(|levels| {
            recognized_codex_picker_efforts(levels).any(|effort| effort == requested)
        })
    };
    if !supported {
        return None;
    }
    if requested_effort == CodexReasoningEffort::Ultra {
        // Ultra is a Codex V2 orchestration preference. It is deliberately
        // kept out of the provider-native catalog default fields.
        return Some(requested.to_string());
    }
    let object = first.as_object_mut()?;
    write_codex_picker_default_reasoning_aliases(object, Some(requested));
    Some(requested.to_string())
}

fn compact_codex_router_provider_label(provider: &str) -> String {
    let characters = provider
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect::<String>();
    match characters.to_lowercase().as_str() {
        "openrouter" => return "ORter".to_string(),
        "opencodezen" => return "OCzen".to_string(),
        _ => {}
    }
    if characters.chars().count() <= 5 {
        return characters;
    }
    let mut separated = String::new();
    let mut previous_lowercase_or_digit = false;
    for character in provider.chars() {
        if previous_lowercase_or_digit && character.is_uppercase() {
            separated.push(' ');
        }
        separated.push(character);
        previous_lowercase_or_digit = character.is_lowercase() || character.is_numeric();
    }
    let words = separated
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if words.len() < 2 {
        return characters.chars().take(5).collect();
    }
    let prefix_count = if words.len() >= 5 { 5 } else { words.len() - 1 };
    let prefix = words
        .iter()
        .take(prefix_count)
        .filter_map(|word| word.chars().next())
        .flat_map(char::to_uppercase)
        .collect::<String>();
    if words.len() >= 5 {
        return prefix;
    }
    let suffix_chars = words.last().unwrap_or(&"").chars().collect::<Vec<_>>();
    let budget = 5usize.saturating_sub(prefix.chars().count());
    format!(
        "{prefix}{}",
        suffix_chars
            .iter()
            .skip(suffix_chars.len().saturating_sub(budget))
            .collect::<String>()
    )
}

fn projected_codex_model_catalog(
    settings: &Value,
    source_models: &CatalogModelIndex<'_>,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    specs: &[CodexCatalogModelSpec],
    reasoning_authoritative_ids: &HashSet<String>,
    compiled_summary_is_authoritative: bool,
) -> Result<(Value, Option<String>), AppError> {
    let generated_catalog = render_codex_model_catalog(specs, config_text, profile)?
        .unwrap_or_else(|| json!({ "models": [] }));
    let mut catalog = enrich_codex_catalog_with_official_metadata_and_authority(
        &generated_catalog,
        reasoning_authoritative_ids,
        compiled_summary_is_authoritative,
    )?;
    if let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) {
        for model in models {
            let Some(id) = codex_model_stable_id(model) else {
                continue;
            };
            let CatalogModelLookup::Found(source) = source_models.lookup(&id) else {
                continue;
            };
            for fields in REASONING_SUMMARY_PICKER_FIELDS {
                let value = declared_reasoning_summary_field(source, fields)
                    .or_else(|| declared_reasoning_summary_field(model, fields));
                if let Some(value) = value.map(ToString::to_string) {
                    for field in fields {
                        model[field] = json!(value);
                    }
                }
            }
        }
    }
    if let Some(fingerprint) = settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
    {
        catalog["ccSwitchRoutingDependencyFingerprint"] = json!(fingerprint);
    }
    let document = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let model_provider = active_codex_model_provider_id(&document)
        .unwrap_or_else(|| CODEX_OPENAI_MODEL_PROVIDER_ID.to_string());
    catalog["ccSwitchModelProvider"] = json!(model_provider);
    apply_codex_multi_agent_transport_policy(&mut catalog, settings);
    let router_effort = apply_codex_router_catalog_preferences(&mut catalog, settings);
    Ok((catalog, router_effort))
}

#[cfg(test)]
fn prepare_codex_config_text_with_model_catalog_impl(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<String, AppError> {
    prepare_codex_config_text_with_model_catalog_compiled(
        settings,
        config_text,
        profile,
        provider_context,
        None,
        None,
        None,
    )
}

/// Use only a fresh compiler artifact to carry target-scoped evidence into
/// the Codex-facing projection. A stored fingerprint by itself grants nothing.
#[cfg(test)]
pub(crate) fn prepare_codex_config_text_with_model_catalog_and_projection_artifact(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
    artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
) -> Result<String, AppError> {
    let reasoning = compiled_reasoning_for_projection(settings, artifact)?;
    prepare_codex_config_text_with_model_catalog_compiled(
        settings,
        config_text,
        profile,
        provider_context,
        Some(&reasoning),
        artifact.common_reasoning_effort(),
        Some(&artifact.router_provider_id),
    )
}

#[cfg(test)]
fn prepare_codex_config_text_with_model_catalog_compiled(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
    compiled_reasoning: Option<&CompiledReasoning>,
    common_reasoning_effort: Option<SubagentReasoningEffort>,
    logical_provider: Option<&str>,
) -> Result<String, AppError> {
    let prepared = plan_codex_config_with_model_catalog_compiled(
        settings,
        config_text,
        profile,
        provider_context,
        compiled_reasoning,
        common_reasoning_effort,
        CodexCatalogOwner {
            logical_provider,
            ..Default::default()
        },
    )?;
    prepared.publish(settings, provider_context)?;
    Ok(prepared.config_text)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CodexCatalogOwner<'a> {
    pub(crate) logical_provider: Option<&'a str>,
    pub(crate) is_official: bool,
}

pub(crate) struct PreparedCodexConfig {
    pub(crate) config_text: String,
    pub(crate) owns_official_context: bool,
    catalog: Option<PreparedCodexCatalog>,
}

struct PreparedCodexCatalog {
    path: PathBuf,
    contents: Value,
    specs: Vec<CodexCatalogModelSpec>,
    reasoning_authoritative_ids: HashSet<String>,
}

impl PreparedCodexConfig {
    pub(crate) fn matches_published_catalog(&self, config_text: &str) -> bool {
        self.catalog.as_ref().is_none_or(|expected| {
            read_codex_model_catalog_snapshot(config_text)
                .is_ok_and(|actual| actual.as_ref() == Some(&expected.contents))
        })
    }

    #[cfg(test)]
    pub(crate) fn publish(
        &self,
        settings: &Value,
        provider_context: Option<&ProviderClassificationContext>,
    ) -> Result<(), AppError> {
        self.publish_and_commit(settings, provider_context, || Ok(true))
            .map(|_| ())
    }

    pub(crate) fn publish_and_commit(
        &self,
        settings: &Value,
        provider_context: Option<&ProviderClassificationContext>,
        commit: impl FnOnce() -> Result<bool, AppError>,
    ) -> Result<bool, AppError> {
        // Publication may run while a provider switch lock is held. Refresh
        // the official snapshot asynchronously so the writer never waits on
        // the network. Planning and inspection only read the cached snapshot.
        schedule_codex_public_official_catalog_refresh();
        publish_prepared_codex_catalog(
            self.catalog.as_ref(),
            settings,
            provider_context,
            None,
            commit,
        )
    }
}

fn publish_prepared_codex_catalog(
    catalog: Option<&PreparedCodexCatalog>,
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    verify_before_write: Option<&VerifyCatalogPublication<'_>>,
    commit: impl FnOnce() -> Result<bool, AppError>,
) -> Result<bool, AppError> {
    let catalog_path = catalog
        .map(|catalog| catalog.path.clone())
        .unwrap_or_else(get_codex_model_catalog_path);
    publish_codex_catalog_and_models_cache_transactionally(
        &catalog_path,
        catalog.map(|catalog| &catalog.contents),
        &get_codex_models_cache_path(),
        &get_codex_models_cache_backup_path(),
        verify_before_write,
        |changes| {
            if let Some(catalog) = catalog {
                sync_codex_models_cache_with_cc_switch_catalog_and_authority(
                    &catalog.contents,
                    &catalog.reasoning_authoritative_ids,
                )?;
                publish_codex_managed_agent_files(
                    &catalog.specs,
                    codex_subagent_version(settings),
                    settings,
                    provider_context,
                    changes,
                )?;
            } else {
                restore_codex_models_cache_if_cc_switch_owned()?;
                prune_stale_codex_managed_agent_files(
                    &get_codex_agents_dir(),
                    &HashSet::new(),
                    changes,
                )?;
            }
            commit()
        },
    )
}

/// Refresh an already-owned catalog using the current TOML snapshot. Its
/// catalog can depend on the live model, so replan when an external edit is
/// detected.
pub(crate) fn reconcile_codex_live_catalog_atomic<F>(
    settings: &Value,
    profile: CodexCatalogToolProfile,
    provider_context: &ProviderClassificationContext,
    owner: CodexCatalogOwner<'_>,
    validate_live: F,
    verify_provider_revision: &VerifyCatalogPublication<'_>,
) -> Result<String, AppError>
where
    F: Fn(&str) -> Result<(), AppError>,
{
    reconcile_codex_catalog_plan_checked(
        settings,
        Some(provider_context),
        false,
        None,
        Some(verify_provider_revision),
        |live| {
            validate_live(live)?;
            plan_codex_config_with_model_catalog(
                settings,
                live,
                profile,
                Some(provider_context),
                None,
                owner,
            )
        },
    )
}

pub(crate) fn reconcile_codex_catalog_plan<F>(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    schedule_official_refresh: bool,
    auth: Option<&Value>,
    plan: F,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<PreparedCodexConfig, AppError>,
{
    reconcile_codex_catalog_plan_checked(
        settings,
        provider_context,
        schedule_official_refresh,
        auth,
        None,
        plan,
    )
}

fn reconcile_codex_catalog_plan_checked<F>(
    settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    schedule_official_refresh: bool,
    auth: Option<&Value>,
    verify_before_write: Option<&VerifyCatalogPublication<'_>>,
    mut plan: F,
) -> Result<String, AppError>
where
    F: FnMut(&str) -> Result<PreparedCodexConfig, AppError>,
{
    let mut refresh_scheduled = false;
    reconcile_codex_live_config_atomic_impl(
        auth,
        CodexLiveConfigWrite::Managed,
        |live| {
            let prepared = plan(live)?;
            Ok(Some((prepared.config_text, prepared.catalog)))
        },
        |_, catalog, commit| {
            if schedule_official_refresh && !refresh_scheduled {
                schedule_codex_public_official_catalog_refresh();
                refresh_scheduled = true;
            }
            publish_prepared_codex_catalog(
                catalog.as_ref(),
                settings,
                provider_context,
                verify_before_write,
                commit,
            )
        },
    )
}

/// Rebuild a catalog from a provider-derived backup when its Provider record
/// is no longer available. This is a new projection from inline inventory, not
/// a byte-for-byte restore of a captured native config and catalog.
pub(crate) fn reconcile_codex_catalog_from_provider_backup_without_provider_context(
    settings: &Value,
    auth: Option<&Value>,
    mut prepare_config: impl FnMut(&str) -> Result<String, AppError>,
) -> Result<(), AppError> {
    reconcile_codex_catalog_plan(settings, None, true, auth, |live| {
        let config = prepare_config(live)?;
        plan_codex_config_with_model_catalog(
            settings,
            &config,
            CodexCatalogToolProfile::ProxyChat,
            None,
            None,
            CodexCatalogOwner::default(),
        )
    })
    .map(|_| ())
}

pub(crate) fn plan_codex_config_with_model_catalog(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
    artifact: Option<&crate::codex_multirouter::projection::CodexRoutingProjectionArtifact>,
    owner: CodexCatalogOwner<'_>,
) -> Result<PreparedCodexConfig, AppError> {
    let reasoning = artifact
        .map(|artifact| compiled_reasoning_for_projection(settings, artifact))
        .transpose()?;
    plan_codex_config_with_model_catalog_compiled(
        settings,
        config_text,
        profile,
        provider_context,
        reasoning.as_ref(),
        artifact.and_then(|artifact| artifact.common_reasoning_effort()),
        owner,
    )
}

fn plan_codex_config_with_model_catalog_compiled(
    settings: &Value,
    config_text: &str,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
    compiled_reasoning: Option<&CompiledReasoning>,
    common_reasoning_effort: Option<SubagentReasoningEffort>,
    owner: CodexCatalogOwner<'_>,
) -> Result<PreparedCodexConfig, AppError> {
    #[cfg(test)]
    CODEX_CONFIG_PREPARATIONS.with(|count| count.set(count.get() + 1));

    let mut normalized_config = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let existing_instructions = match normalized_config.get("developer_instructions") {
        Some(item) => item.as_str().ok_or_else(|| {
            AppError::Message(
                "Invalid Codex config.toml: developer_instructions must be a string".to_string(),
            )
        })?,
        None => "",
    };
    // Validate app-owned boundaries before deriving a projection.
    let _ = strip_codex_subagent_v2_policy_block(existing_instructions)?;
    let projection_fingerprint = settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty());
    // An explicitly empty inventory owns the generated catalog as well.
    let generates_catalog = catalog_models(settings).is_some() || projection_fingerprint.is_some();
    let owns_official_context = owner.is_official && generates_catalog;
    let normalized_config_text;
    let config_text = if owns_official_context
        || codex_multi_router_is_enabled(settings)
        || codex_document_uses_multi_router(&normalized_config)
    {
        remove_multi_router_context_overrides(&mut normalized_config);
        normalized_config_text = normalized_config.to_string();
        normalized_config_text.as_str()
    } else {
        config_text
    };
    let catalog_path = get_codex_model_catalog_path();
    let source_models = CatalogModelIndex::new(settings);
    let specs = codex_catalog_model_specs_with_compiled_reasoning(
        settings,
        &source_models,
        config_text,
        compiled_reasoning,
    );
    let reasoning_authoritative_ids =
        codex_catalog_reasoning_authoritative_ids(&specs, compiled_reasoning);
    // A compiled router has one Codex-facing contract regardless of a caller's
    // legacy upstream format. Takeover and explicit resync must publish the
    // same template; per-model transport policy is applied from the catalog.
    let profile = if projection_fingerprint.is_some() {
        CodexCatalogToolProfile::NativeResponses
    } else {
        profile
    };

    // 只使用与本次配置匹配的 runtime 声明；不借用其他已安装 Desktop 的版本。
    // 已知严格诊断生效时只保留 catalog 指针。
    let write_inline_provider_models = projection_write_inline_provider_models(config_text);

    // An explicitly empty included list must replace stale picker models, not
    // restore official models. Only an absent/malformed inventory relinquishes ownership.
    if generates_catalog {
        let (mut catalog, router_effort) = projected_codex_model_catalog(
            settings,
            &source_models,
            config_text,
            profile,
            &specs,
            &reasoning_authoritative_ids,
            compiled_reasoning.is_some(),
        )?;
        let logical_provider = owner
            .logical_provider
            .or_else(|| codex_catalog_router_id(settings));
        bind_codex_catalog_revision(&mut catalog, logical_provider);
        let config_text = set_codex_model_catalog_projection_fields(
            config_text,
            Some(&catalog_path),
            Some(&specs),
            Some(&catalog),
            write_inline_provider_models,
        )?;
        let mut doc = config_text
            .parse::<DocumentMut>()
            .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
        if projection_fingerprint.is_some() && specs.first().is_some_and(|model| model.is_default) {
            if let Some(effort) = router_effort {
                doc["model_reasoning_effort"] = toml_edit::value(effort);
            } else if let Some(effort) = common_reasoning_effort {
                // The validated artifact carries provenance from the actual
                // current Common Config source, even when its value equals an
                // old Router pin. It is a user-owned fallback, not a native
                // capability declaration or a second persisted default.
                doc["model_reasoning_effort"] = toml_edit::value(effort.as_str());
            } else {
                // The current top model owns the Router default. Once its
                // override is absent/unsupported, relinquish the old pin so
                // stale max/Ultra cannot outlive the canonical preference.
                // Standalone providers and an explicitly selected other model
                // keep their independently owned root effort.
                doc.as_table_mut().remove("model_reasoning_effort");
            }
        }
        ensure_codex_multi_agent_reserved_schema_compatible(
            &mut doc,
            codex_subagent_version(settings),
            codex_multi_router_requires_non_reserved_agent_namespace(settings),
        );
        let config_text =
            if codex_multi_router_is_enabled(settings) || codex_document_uses_multi_router(&doc) {
                remove_multi_router_context_overrides(&mut doc);
                doc.to_string()
            } else {
                config_text
            };
        let disable_web_search = match profile {
            CodexCatalogToolProfile::Anthropic => true,
            CodexCatalogToolProfile::NativeResponses => {
                codex_native_gateway_rejects_web_search(&config_text)
            }
            CodexCatalogToolProfile::ProxyChat => false,
        };
        let config_text =
            set_codex_native_web_search_field(&config_text, settings, disable_web_search)?;
        let config_text = project_codex_subagent_v2_parent_instructions(
            settings,
            &config_text,
            &specs,
            codex_subagent_version(settings),
            provider_context,
        )?;
        Ok(PreparedCodexConfig {
            config_text,
            owns_official_context,
            catalog: Some(PreparedCodexCatalog {
                path: catalog_path,
                contents: catalog,
                specs,
                reasoning_authoritative_ids,
            }),
        })
    } else {
        let config_text = set_codex_model_catalog_projection_fields(
            config_text,
            None,
            None,
            None,
            write_inline_provider_models,
        )?;
        let config_text = set_codex_native_web_search_field(
            &config_text,
            settings,
            profile == CodexCatalogToolProfile::Anthropic
                || (profile == CodexCatalogToolProfile::NativeResponses
                    && codex_native_gateway_rejects_web_search(&config_text)),
        )?;
        let config_text = project_codex_subagent_v2_parent_instructions(
            settings,
            &config_text,
            &[],
            codex_subagent_version(settings),
            provider_context,
        )?;
        Ok(PreparedCodexConfig {
            config_text,
            owns_official_context,
            catalog: None,
        })
    }
}

/// Publish a schema-v2 MultiRouter catalog/config/cache projection and prove the atomic files can
/// be read back. The caller persists `projection_pending` when this function or its proof fails;
/// Provider/route declarations remain the database truth throughout.
#[cfg(test)]
pub(crate) fn publish_codex_multirouter_projection(
    projection_settings: &Value,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    publish_codex_multirouter_projection_impl(projection_settings, None)
}

/// Publish a Provider-derived projection using a classification snapshot from
/// the same database boundary. This is the production entry point for schema-v2
/// MultiRouter publication; Router records never persist this derived context.
pub(crate) fn publish_codex_multirouter_projection_for_database(
    db: &crate::database::Database,
    artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    publish_codex_multirouter_projection_with_provider_config(db, artifact, None)
}

pub(crate) fn publish_codex_multirouter_projection_with_provider_config(
    db: &Database,
    artifact: &CodexRoutingProjectionArtifact,
    provider_config: Option<&str>,
) -> Result<ProjectionReadBack, AppError> {
    let providers = db.get_all_providers("codex")?.into_iter().collect();
    CodexProjectionInputs::new(db, artifact, &providers)?
        .publish_with_provider_config(provider_config, None)
}

/// Provider-derived inputs shared within one live projection attempt.
pub(crate) struct CodexProjectionInputs<'a> {
    db: &'a Database,
    artifact: &'a CodexRoutingProjectionArtifact,
    providers: &'a HashMap<String, Provider>,
    provider_context: ProviderClassificationContext,
    compiled_reasoning: CompiledReasoning,
}

impl<'a> CodexProjectionInputs<'a> {
    pub(crate) fn new(
        db: &'a Database,
        artifact: &'a CodexRoutingProjectionArtifact,
        providers: &'a HashMap<String, Provider>,
    ) -> Result<Self, AppError> {
        Ok(Self {
            db,
            artifact,
            providers,
            provider_context: ProviderClassificationContext::from_providers(providers.values()),
            compiled_reasoning: compiled_reasoning_for_projection(
                &artifact.projection_settings,
                artifact,
            )?,
        })
    }

    fn plan_auth(&self, live: &str) -> Result<Option<String>, AppError> {
        crate::services::proxy::ProxyService::plan_codex_v2_takeover_auth_config(
            self.db,
            self.artifact,
            live,
            self.providers,
        )
    }

    pub(crate) fn publish_with_provider_config(
        &self,
        provider_config: Option<&str>,
        common_edit: Option<&CodexCommonConfigEdit>,
    ) -> Result<ProjectionReadBack, AppError> {
        self.publish(
            CodexRouterConfigOverlay {
                provider_config,
                common_edit,
            },
            None,
        )
    }

    pub(crate) fn publish_after_official_refresh(
        &self,
        scope: OfficialCatalogRefreshScope,
        verify_provider_revision: &dyn Fn() -> Result<(), AppError>,
    ) -> Result<ProjectionReadBack, AppError> {
        self.publish(
            CodexRouterConfigOverlay::default(),
            Some(OfficialCatalogRefreshPublication {
                scope,
                verify_provider_revision,
            }),
        )
    }

    fn publish(
        &self,
        overlay: CodexRouterConfigOverlay<'_>,
        refresh: Option<OfficialCatalogRefreshPublication<'_>>,
    ) -> Result<ProjectionReadBack, AppError> {
        publish_codex_multirouter_projection_compiled(
            &self.artifact.projection_settings,
            Some(&self.provider_context),
            Some(&self.compiled_reasoning),
            self.artifact.common_reasoning_effort(),
            overlay,
            refresh,
            Some(&|live: &str| self.plan_auth(live)),
        )
    }

    pub(crate) fn read_back(&self) -> Result<ProjectionReadBack, AppError> {
        read_back_codex_multirouter_projection_compiled(
            &self.artifact.projection_settings,
            Some(&self.provider_context),
            Some(&self.compiled_reasoning),
            Some(&|live: &str| self.plan_auth(live)),
        )
    }
}

#[cfg(test)]
fn publish_codex_multirouter_projection_impl(
    projection_settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    publish_codex_multirouter_projection_compiled(
        projection_settings,
        provider_context,
        None,
        None,
        CodexRouterConfigOverlay::default(),
        None,
        None,
    )
}

type PlanCodexAuthConfig<'a> = dyn Fn(&str) -> Result<Option<String>, AppError> + 'a;

struct OfficialCatalogRefreshPublication<'a> {
    scope: OfficialCatalogRefreshScope,
    verify_provider_revision: &'a VerifyCatalogPublication<'a>,
}

fn codex_router_facade_is_installed(document: &DocumentMut) -> bool {
    let provider = CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID;
    document.get("model_provider").and_then(Item::as_str) == Some(provider)
        && document
            .get("model_providers")
            .and_then(|providers| providers.get(provider))
            .and_then(|provider| provider.get("base_url"))
            .and_then(Item::as_str)
            .is_some_and(|base_url| !base_url.trim().is_empty())
}

fn codex_router_projection_config<'a>(
    live: &'a str,
    provider_config: Option<&str>,
) -> Result<std::borrow::Cow<'a, str>, AppError> {
    let mut live_document = live
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Config(format!("Invalid live Codex config.toml: {error}")))?;
    if codex_router_facade_is_installed(&live_document) {
        let Some(provider_config) = provider_config else {
            return Ok(live.into());
        };
        let provider_config = normalize_codex_config_text_for_live_read(provider_config)?;
        let provider_document = provider_config.parse::<DocumentMut>().map_err(|error| {
            AppError::Config(format!("Invalid provider Codex config.toml: {error}"))
        })?;
        // The active facade owns routing and credentials. V2 records can
        // retain an older provider's TOML or store preferences alone.
        merge_codex_provider_preferences(&mut live_document, &provider_document, |key| {
            !matches!(
                key,
                "model_provider"
                    | "model_catalog_json"
                    | "openai_base_url"
                    | "base_url"
                    | "wire_api"
                    | "experimental_bearer_token"
            )
        });
        remove_multi_router_context_overrides(&mut live_document);
        apply_codex_desktop_reasoning_efforts(&mut live_document);
        return Ok(live_document.to_string().into());
    }

    if let Some(provider_config) = provider_config {
        let merged = merge_codex_provider_config_texts(live, provider_config)?;
        let document = merged.parse::<DocumentMut>().map_err(|error| {
            AppError::Config(format!("Invalid merged Codex config.toml: {error}"))
        })?;
        if codex_router_facade_is_installed(&document) {
            return Ok(merged.into());
        }
    }
    Err(AppError::Config(
        "Activate the Codex Router before publishing its live model catalog".to_string(),
    ))
}

#[derive(Default)]
struct CodexRouterConfigOverlay<'a> {
    provider_config: Option<&'a str>,
    common_edit: Option<&'a CodexCommonConfigEdit>,
}

fn publish_codex_multirouter_projection_compiled(
    projection_settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    compiled_reasoning: Option<&CompiledReasoning>,
    common_reasoning_effort: Option<SubagentReasoningEffort>,
    overlay: CodexRouterConfigOverlay<'_>,
    refresh: Option<OfficialCatalogRefreshPublication<'_>>,
    plan_auth: Option<&PlanCodexAuthConfig<'_>>,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    let _expected_fingerprint = projection_settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
        .ok_or_else(|| {
            AppError::Message(
                "Codex MultiRouter projection dependency fingerprint is missing".to_string(),
            )
        })?;
    reconcile_codex_catalog_plan_checked(
        projection_settings,
        provider_context,
        refresh.is_none(),
        None,
        refresh
            .as_ref()
            .map(|refresh| refresh.verify_provider_revision),
        |live_config| {
            if let Some(refresh) = &refresh {
                refresh
                    .scope
                    .verify_live_config(live_config, &get_codex_config_dir())
                    .map_err(|reason| AppError::Config(reason.to_string()))?;
            }
            // Provider preferences and the compiled catalog share one config write.
            let config = codex_router_projection_config(live_config, overlay.provider_config)?;
            // A Common Config save applies to the current live snapshot even when
            // proxy takeover suppresses the provider TOML overlay. Preserve the
            // existing separation between live MCP and provider settings.
            let config = match overlay.common_edit {
                Some(edit) => edit.apply_without_mcp(&config)?.into(),
                None => config,
            };
            let config = config.as_ref();
            let auth_config = plan_auth.map(|plan| plan(config)).transpose()?.flatten();
            plan_codex_config_with_model_catalog_compiled(
                projection_settings,
                auth_config.as_deref().unwrap_or(config),
                CodexCatalogToolProfile::NativeResponses,
                provider_context,
                compiled_reasoning,
                common_reasoning_effort,
                CodexCatalogOwner::default(),
            )
        },
    )?;

    read_back_codex_multirouter_projection_compiled(
        projection_settings,
        provider_context,
        compiled_reasoning,
        plan_auth,
    )
}

pub(crate) fn read_back_codex_multirouter_projection_for_database(
    db: &crate::database::Database,
    artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    let providers = db
        .get_all_providers("codex")?
        .into_iter()
        .collect::<HashMap<_, _>>();
    read_back_codex_multirouter_projection_with_providers(db, artifact, &providers)
}

pub(crate) fn read_back_codex_multirouter_projection_with_providers(
    db: &Database,
    artifact: &CodexRoutingProjectionArtifact,
    providers: &HashMap<String, Provider>,
) -> Result<ProjectionReadBack, AppError> {
    CodexProjectionInputs::new(db, artifact, providers)?.read_back()
}

#[cfg(test)]
fn read_back_codex_multirouter_projection_impl(
    projection_settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    read_back_codex_multirouter_projection_compiled(
        projection_settings,
        provider_context,
        None,
        None,
    )
}

fn read_back_codex_multirouter_projection_compiled(
    projection_settings: &Value,
    provider_context: Option<&ProviderClassificationContext>,
    compiled_reasoning: Option<&CompiledReasoning>,
    plan_auth: Option<&PlanCodexAuthConfig<'_>>,
) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, AppError> {
    let expected_fingerprint = projection_settings
        .pointer("/codexRoutingProjection/dependencyFingerprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
        .ok_or_else(|| {
            AppError::Message(
                "Codex MultiRouter projection dependency fingerprint is missing".to_string(),
            )
        })?;

    let live_after = read_codex_config_text()?;
    let facade_verified = plan_auth
        .map(|plan| plan(&live_after))
        .transpose()?
        .flatten()
        .is_none();
    let source_models = CatalogModelIndex::new(projection_settings);
    let specs = codex_catalog_model_specs_with_compiled_reasoning(
        projection_settings,
        &source_models,
        &live_after,
        compiled_reasoning,
    );
    let reasoning_authoritative_ids =
        codex_catalog_reasoning_authoritative_ids(&specs, compiled_reasoning);
    let (mut expected_catalog, _) = projected_codex_model_catalog(
        projection_settings,
        &source_models,
        &live_after,
        CodexCatalogToolProfile::NativeResponses,
        &specs,
        &reasoning_authoritative_ids,
        compiled_reasoning.is_some(),
    )?;
    let expected_revision = bind_codex_catalog_revision(
        &mut expected_catalog,
        codex_catalog_router_id(projection_settings),
    );
    let live_document = live_after.parse::<DocumentMut>().ok();
    let live_revision = codex_model_catalog_revision_from_config(&live_after);
    let config_revision_matches = live_revision.as_deref() == Some(expected_revision.as_str());
    let catalog: Value = read_json_file(&get_codex_model_catalog_path())?;
    let read_fingerprint = catalog
        .get("ccSwitchRoutingDependencyFingerprint")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let catalog_verified = config_revision_matches
        && read_fingerprint == expected_fingerprint
        && catalog == expected_catalog;
    let config_verified = config_revision_matches
        && live_document.is_some_and(|document| {
            if !codex_router_facade_is_installed(&document) {
                return false;
            }
            if document.get("model_context_window").is_some()
                || document.get("model_auto_compact_token_limit").is_some()
            {
                return false;
            }
            let pointer_matches = document
                .get("model_catalog_json")
                .and_then(|value| value.as_str())
                .is_some_and(|path| Path::new(path) == get_codex_model_catalog_path());
            let expected_catalog_is_empty = expected_catalog
                .get("models")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            if !pointer_matches && !expected_catalog_is_empty {
                return false;
            }
            if !projection_write_inline_provider_models(&live_after)
                && managed_codex_history_alias_has_models(&document)
            {
                return false;
            }
            let mut expected_document = document.clone();
            if projection_write_inline_provider_models(&live_after) {
                set_active_codex_provider_models(
                    &mut expected_document,
                    &specs,
                    Some(&expected_catalog),
                );
            } else {
                remove_active_codex_provider_models(&mut expected_document);
                remove_managed_codex_history_alias_models(&mut expected_document);
            }
            let Ok(observed_config) = live_after.parse::<toml::Value>() else {
                return false;
            };
            let Ok(expected_parent_projection) = project_codex_subagent_v2_parent_instructions(
                projection_settings,
                &expected_document.to_string(),
                &specs,
                codex_subagent_version(projection_settings),
                provider_context,
            ) else {
                return false;
            };
            let Ok(expected_config) = expected_parent_projection.parse::<toml::Value>() else {
                return false;
            };
            let observed_policy = observed_config
                .get("developer_instructions")
                .and_then(toml::Value::as_str)
                .and_then(codex_subagent_managed_policy_block);
            let expected_policy = expected_config
                .get("developer_instructions")
                .and_then(toml::Value::as_str)
                .and_then(codex_subagent_managed_policy_block);
            if expected_policy.is_none() || observed_policy != expected_policy {
                return false;
            }
            let provider_models = |config: &toml::Value| {
                config
                    .get("model_providers")
                    .and_then(|providers| providers.get(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID))
                    .and_then(|provider| provider.get("models"))
                    .cloned()
            };
            provider_models(&observed_config) == provider_models(&expected_config)
        });
    let cache_verified = match read_json_file_if_exists(&get_codex_models_cache_path())? {
        // On initial publication the TOML catalog can be usable before Codex
        // has recorded its client version. A versioned backup makes the
        // missing live cache recoverable and part of the read-back contract.
        None => read_json_file_if_exists(&get_codex_models_cache_backup_path())?
            .as_ref()
            .and_then(official_models_backup_client_version)
            .is_none(),
        Some(cache) if codex_models_cache_client_version(&cache).is_none() => {
            !codex_models_cache_is_cc_switch_owned(&cache)
        }
        Some(cache)
            if !codex_models_cache_is_cc_switch_owned(&cache)
                || !config_revision_matches
                || cache.get(CODEX_CATALOG_REVISION_FIELD)
                    != expected_catalog.get(CODEX_CATALOG_REVISION_FIELD)
                || cache.get("ccSwitchModelProvider")
                    != expected_catalog.get("ccSwitchModelProvider")
                || cache
                    .get("ccSwitchRoutingDependencyFingerprint")
                    .and_then(Value::as_str)
                    != Some(expected_fingerprint) =>
        {
            false
        }
        Some(cache) => {
            let official_models = codex_official_models_snapshot().unwrap_or_default();
            projected_codex_models_cache_entries(
                &expected_catalog,
                &official_models,
                &reasoning_authoritative_ids,
            )
            .as_ref()
            .zip(cache.get("models").and_then(Value::as_array))
            .is_some_and(|(expected, observed)| expected == observed)
        }
    };
    let agent_files_verified =
        verify_codex_subagent_role_files_with_specs(projection_settings, provider_context, &specs)?
            .iter()
            .all(|file| file.exists && file.content_matches);

    Ok(crate::codex_multirouter::projection::ProjectionReadBack {
        dependency_fingerprint: read_fingerprint,
        catalog_verified,
        config_verified: config_verified && facade_verified,
        cache_verified,
        agent_files_verified,
    })
}

/// 模型目录文件读取上限（32 MiB）。目录 JSON 正常只有几百 KiB；超过则视为异常，
/// 避免指向外部大文件时耗尽内存。
pub(crate) const MAX_CODEX_CATALOG_BYTES: u64 = 32 * 1024 * 1024;

/// Read the generated primary catalog paired with this exact TOML snapshot.
pub(crate) fn read_codex_model_catalog_snapshot(
    config_text: &str,
) -> Result<Option<Value>, AppError> {
    let document = config_text
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Config(format!("Invalid Codex config.toml: {error}")))?;
    let revision = codex_catalog_revision_in_document(&document)
        .map(str::to_string)
        .or_else(|| codex_empty_catalog_revision_in_text(config_text));
    let missing = || {
        if revision.is_some() {
            Err(AppError::Config(
                "Codex model catalog does not match the live config revision".into(),
            ))
        } else {
            Ok(None)
        }
    };
    let catalog_path = if codex_empty_catalog_revision_in_text(config_text).is_some() {
        // The standalone marker is authoritative for an intentionally empty
        // catalog, even when an external native pointer is preserved.
        get_codex_model_catalog_path()
    } else if let Some(path) =
        resolve_cc_switch_catalog_path_in_document(&document, &get_codex_config_dir())
    {
        path
    } else {
        return missing();
    };
    let text = match read_codex_model_catalog_text(&catalog_path) {
        Ok(text) => text,
        Err(AppError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return missing();
        }
        Err(error) => return Err(error),
    };
    let Ok(catalog) = serde_json::from_str::<Value>(&text) else {
        return missing();
    };
    if !catalog.get("models").is_some_and(Value::is_array)
        || !codex_model_catalog_matches_live_snapshot(
            &catalog,
            active_codex_model_provider_id(&document).as_deref(),
            revision.as_deref(),
            true,
        )
    {
        return missing();
    }
    Ok(Some(catalog))
}

pub(crate) fn read_codex_model_catalog_simplified(
    config_text: &str,
) -> Result<Option<Value>, AppError> {
    let Some(catalog) = read_codex_model_catalog_snapshot(config_text)? else {
        return Ok(None);
    };
    Ok(build_simplified_catalog(config_text, &catalog))
}

/// Restore the captured catalog and regenerate its cache before committing TOML.
pub(crate) fn restore_codex_model_catalog_snapshot(
    catalog: &Value,
    config_text: &str,
    auth: Option<&Value>,
) -> Result<(), AppError> {
    let _guard = codex_live_write_lock()
        .lock()
        .map_err(|_| AppError::Config("Codex live config write lock is poisoned".into()))?;
    let config_dir = get_codex_config_dir();
    let config_path = get_codex_config_path();
    let document = config_text
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Config(format!("Invalid Codex config.toml: {error}")))?;
    let empty_marker_revision = codex_empty_catalog_revision_in_text(config_text);
    let has_managed_pointer = document
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(codex_model_catalog_path_is_cc_switch_owned);
    // When the native client rejects an empty catalog pointer, the projection
    // keeps the user's external pointer and stores the CCSwitch revision in a
    // comment-only marker. Restore the managed canonical artifact in that case
    // without rewriting the user's pointer.
    let marker_only_empty_catalog = empty_marker_revision.is_some() && !has_managed_pointer;
    let catalog_path = if marker_only_empty_catalog {
        get_codex_model_catalog_path()
    } else {
        resolve_cc_switch_catalog_path_in_document(&document, &config_dir)
            .ok_or_else(|| AppError::Config("Codex catalog restore pointer is invalid".into()))?
    };
    let parent = catalog_path.parent().expect("catalog path has a parent");
    let config_revision = if marker_only_empty_catalog {
        empty_marker_revision.as_deref()
    } else {
        codex_catalog_revision_in_document(&document)
    };
    let real_parent = fs::canonicalize(parent).map_err(|error| AppError::io(parent, error))?;
    let real_config_dir =
        fs::canonicalize(&config_dir).map_err(|error| AppError::io(&config_dir, error))?;
    if !path_is_within(&real_config_dir, &real_parent)
        || !codex_model_catalog_matches_live_snapshot(
            catalog,
            active_codex_model_provider_id(&document).as_deref(),
            config_revision,
            true,
        )
        || (marker_only_empty_catalog
            && !catalog
                .get("models")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty))
    {
        return Err(AppError::Config(
            "Codex catalog restore does not match the backed-up config".into(),
        ));
    }
    let write_live = || {
        if let Some(auth) = auth {
            return write_codex_live_atomic_locked(auth, Some(config_text));
        }
        write_text_file(&config_path, config_text)?;
        record_codex_managed_config_write(config_text);
        Ok(())
    };
    // Older snapshots could capture a partial, untagged native catalog.
    // Preserve their config pointer without publishing the incomplete payload.
    if config_revision.is_none() && validate_generated_codex_catalog(catalog).is_err() {
        return write_live();
    }
    let reasoning_authoritative_ids = catalog
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(codex_model_stable_id)
        .collect::<HashSet<_>>();
    publish_codex_catalog_and_models_cache_transactionally(
        &real_parent.join(
            catalog_path
                .file_name()
                .expect("catalog path has a filename"),
        ),
        Some(catalog),
        &get_codex_models_cache_path(),
        &get_codex_models_cache_backup_path(),
        None,
        |_| {
            sync_codex_models_cache_with_cc_switch_catalog_and_authority(
                catalog,
                &reasoning_authoritative_ids,
            )?;
            write_live()?;
            Ok(true)
        },
    )
    .map(|_| ())
}

/// 安全地读取文件为字符串，并在超过字节上限时返回错误。
pub(crate) fn read_limited_string(path: &Path, max_bytes: u64) -> Result<String, AppError> {
    let metadata = fs::metadata(path).map_err(|error| AppError::io(path, error))?;
    if metadata.len() > max_bytes {
        return Err(AppError::Config(format!(
            "文件 {} 超过大小上限 {} 字节",
            path.display(),
            max_bytes
        )));
    }
    fs::read_to_string(path).map_err(|error| AppError::io(path, error))
}

/// Read the cc-switch Codex model catalog file with a size cap.
pub(crate) fn read_codex_model_catalog_text(path: &Path) -> Result<String, AppError> {
    read_limited_string(path, MAX_CODEX_CATALOG_BYTES)
}

/// Given `config.toml` text, resolve the on-disk path of the cc-switch–owned
/// catalog file (returns `None` if `model_catalog_json` is absent or points at
/// a file we don't own). Relative paths are resolved under `base_dir`;
/// absolute paths must still be inside `base_dir`.
pub(crate) fn resolve_cc_switch_catalog_path(
    config_text: &str,
    base_dir: &Path,
) -> Option<PathBuf> {
    let doc = config_text.parse::<DocumentMut>().ok()?;
    resolve_cc_switch_catalog_path_in_document(&doc, base_dir)
}

pub(crate) fn resolve_cc_switch_catalog_path_in_document(
    doc: &DocumentMut,
    base_dir: &Path,
) -> Option<PathBuf> {
    let catalog_path_str = doc
        .get("model_catalog_json")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let referenced_path = Path::new(catalog_path_str);
    let is_cc_switch_owned = referenced_path.file_name().and_then(|name| name.to_str())
        == Some(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
    if !is_cc_switch_owned {
        return None;
    }

    // 注意（有意的行为变更）：Windows 上 `/…` 形式的旧 WSL 风格 Linux 路径也会
    // 被视为绝对路径，从而在下方的包含性校验中失败——此前这类路径会因无法匹配
    // 生成文件名而回退为按文件名解析、碰巧能工作。可接受：下一次切换供应商时
    // 写入侧会重新落一个裸文件名，配置自愈（见
    // `set_catalog_json_none_removes_cc_switch_owned_by_filename` 的场景注释）。
    let is_unix_absolute = catalog_path_str.starts_with('/');
    let resolved = if referenced_path.is_absolute() || is_unix_absolute {
        referenced_path.to_path_buf()
    } else {
        base_dir.join(referenced_path)
    };

    if !path_is_within(base_dir, &resolved) {
        log::warn!("Codex model_catalog_json 指向配置目录外");
        return None;
    }

    // 词法包含不等于运行时包含：配置目录内的符号链接（如 ~/.codex/link ->
    // /etc）能让 `link/cc-switch-model-catalog.json` 通过上面的检查，读取却
    // 落到目录外。文件存在时把真实路径 canonicalize 出来再校验一次，并把
    // canonical 路径返回给调用方——后续读取不再经过 symlink 组件。
    if resolved.exists() {
        let canonical = match fs::canonicalize(&resolved) {
            Ok(path) => path,
            Err(_) => {
                log::warn!("Codex model_catalog_json canonicalize 失败");
                return None;
            }
        };
        // base 同样 canonicalize，保证两侧前缀一致（Windows \\?\、
        // macOS /tmp -> /private/tmp）；base 失败时退回词法 base——
        // 词法 base 与 canonical 路径比较只会误拒（退化为不读），不会误放。
        let canonical_base = fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
        if !path_is_within(&canonical_base, &canonical) {
            log::warn!("Codex model_catalog_json 经符号链接解析到配置目录外");
            return None;
        }
        return Some(canonical);
    }

    Some(resolved)
}

#[derive(Clone, Copy)]
pub(crate) enum OfficialCatalogRefreshScope {
    Takeover,
    ActiveRouter,
}

impl OfficialCatalogRefreshScope {
    pub(crate) fn verify_live_config(
        self,
        config_text: &str,
        config_dir: &Path,
    ) -> Result<(), &'static str> {
        let document = config_text
            .parse::<DocumentMut>()
            .map_err(|_| "codex_config_unreadable")?;
        if active_codex_model_provider_id(&document).as_deref()
            != Some(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
        {
            return Err("provider_not_cc_switch_router");
        }
        // A canonical empty catalog intentionally omits the native pointer for
        // current Codex clients. The standalone marker is CCSwitch-owned state,
        // but only a properly formed catalog revision qualifies; arbitrary
        // comments must never be treated as ownership evidence. This applies to
        // both takeover and active-router refreshes, including a preserved
        // external user pointer.
        if codex_empty_catalog_marker_is_valid(config_text) {
            return Ok(());
        }
        // An explicit request for the active V2 router may recover a lost pointer.
        if matches!(self, Self::ActiveRouter) && document.get("model_catalog_json").is_none() {
            return Ok(());
        }
        resolve_cc_switch_catalog_path_in_document(&document, config_dir)
            .map(|_| ())
            .ok_or("catalog_not_cc_switch_owned")
    }
}

/// Pure reverse-parsing core: convert Codex catalog JSON text back into the
/// frontend's simplified model-mapping shape. Omit labels and context windows
/// that equal the generated defaults, and keep a deliberately empty inventory.
fn build_simplified_catalog(config_text: &str, catalog: &Value) -> Option<Value> {
    let models = catalog.get("models").and_then(|m| m.as_array())?;

    let default_context_window =
        extract_codex_top_level_u64(config_text, "model_context_window").unwrap_or(128_000);

    let mut entries = Vec::with_capacity(models.len());
    for entry in models {
        let Some(model) = entry
            .get("slug")
            .or_else(|| entry.get("model"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let mut obj = serde_json::Map::new();
        obj.insert("model".to_string(), json!(model));

        if let Some(display_name) = entry
            .get("display_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != model)
        {
            obj.insert("displayName".to_string(), json!(display_name));
        }

        if let Some(context_window) = entry
            .get("context_window")
            .and_then(|v| v.as_u64())
            .filter(|v| *v > 0 && *v != default_context_window)
        {
            obj.insert("contextWindow".to_string(), json!(context_window));
        }

        if let Some(parallel) = entry
            .get("supports_parallel_tool_calls")
            .and_then(|v| v.as_bool())
        {
            obj.insert("supportsParallelToolCalls".to_string(), json!(parallel));
        }
        if let Some(modalities) = entry.get("input_modalities").and_then(|v| v.as_array()) {
            let modalities = modalities
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let inferred = codex_catalog_input_modalities(model, None);
            if !modalities.is_empty() && modalities != inferred {
                obj.insert("inputModalities".to_string(), json!(modalities));
            }
        }

        entries.push(Value::Object(obj));
    }

    if entries.is_empty() && !models.is_empty() {
        return None;
    }

    Some(json!({ "models": entries }))
}

#[cfg(test)]
fn build_simplified_catalog_from_texts(config_text: &str, catalog_text: &str) -> Option<Value> {
    let catalog = serde_json::from_str(catalog_text).ok()?;
    build_simplified_catalog(config_text, &catalog)
}

/// 判断 TOML 节点是否是表结构。
///
/// A provider snapshot may contain the entire old config.toml. Only routing
/// and model-specific settings can replace a native preference on switch.
fn codex_provider_owns_root_setting(key: &str) -> bool {
    matches!(
        key,
        "model"
            | "model_provider"
            | "review_model"
            | "model_catalog_json"
            | "openai_base_url"
            | "base_url"
            | "wire_api"
            | "experimental_bearer_token"
            | "model_reasoning_effort"
            | "model_reasoning_summary"
            | "model_verbosity"
            | "model_context_window"
            | "model_auto_compact_token_limit"
    )
}

/// 将 provider 需要的配置叠加到 live 表里，冲突时保留 provider。
///
/// 这个方向只用于真正由 provider 管理的字段；用户自有表结构通过
/// `merge_missing_codex_toml_item` 只补缺失值，避免旧备份覆盖新设置。
fn merge_codex_toml_item_prefer_provider(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            merge_codex_toml_table_like_prefer_provider(target_table, source_table);
            return;
        }
    }

    *target = source.clone();
}

/// 递归合并 TOML 表，provider 侧同名键优先。
fn merge_codex_toml_table_like_prefer_provider(target: &mut dyn TableLike, source: &dyn TableLike) {
    for (key, source_item) in source.iter() {
        match target.get_mut(key) {
            Some(target_item) => merge_codex_toml_item_prefer_provider(target_item, source_item),
            None => {
                target.insert(key, source_item.clone());
            }
        }
    }
}

/// 将 provider 表结构里 live 缺失的子项补进 live 配置，已有项一律保留 live。
///
/// 这用于兼容 CC Switch 的 common config snippet：snippet 可能给 Codex 增加
/// `[mcp_servers.*]` 等表段；但如果用户 live 配置已经有同名项，历史 provider
/// 快照不能覆盖用户当前值。
fn merge_missing_codex_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            merge_missing_codex_toml_table_like(target_table, source_table);
            return;
        }
    }

    if target.is_none() {
        *target = source.clone();
    }
}

/// 递归补齐 TOML 表中缺失的键，冲突时保留 target。
fn merge_missing_codex_toml_table_like(target: &mut dyn TableLike, source: &dyn TableLike) {
    for (key, source_item) in source.iter() {
        match target.get_mut(key) {
            Some(target_item) => merge_missing_codex_toml_item(target_item, source_item),
            None => {
                target.insert(key, source_item.clone());
            }
        }
    }
}

// 只移除 CC Switch 自己生成的模型目录指针，避免误删用户手写的 catalog。
fn remove_codex_empty_catalog_revision_marker(doc: &mut DocumentMut) {
    let updated = replace_codex_empty_catalog_revision_marker(&doc.to_string(), None);
    if let Ok(parsed) = updated.parse::<DocumentMut>() {
        *doc = parsed;
    }
}

// 只移除 CC Switch 自己生成的模型目录指针，避免误删用户手写的 catalog。
fn remove_cc_switch_model_catalog_json_if_stale(doc: &mut DocumentMut) {
    let should_remove = doc
        .get("model_catalog_json")
        .and_then(|item| item.as_str())
        .map(codex_model_catalog_path_is_cc_switch_owned)
        .unwrap_or(false);
    if should_remove {
        doc.as_table_mut().remove("model_catalog_json");
    }
    // A marker-only empty catalog has no native pointer for recent Codex
    // clients. It is still CCSwitch-owned state and must not outlive the
    // provider switch that removes the managed catalog.
    remove_codex_empty_catalog_revision_marker(doc);
}

// 退出官方兜底时清掉当前自定义 provider 表，避免旧 router 的本地 base_url 残留。
fn remove_active_custom_codex_model_provider_section(doc: &mut DocumentMut) {
    let Some(provider_id) = active_codex_model_provider_id(doc) else {
        return;
    };
    if !is_custom_codex_model_provider_id(&provider_id) {
        return;
    }

    let should_remove_container = doc
        .get_mut("model_providers")
        .and_then(|item| item.as_table_like_mut())
        .map(|table| {
            table.remove(&provider_id);
            table.is_empty()
        })
        .unwrap_or(false);

    if should_remove_container {
        doc.as_table_mut().remove("model_providers");
    }
}

/// 判断一个 Codex provider 表是否仍携带本地接管占位 token。
///
/// 这类表通常来自 takeover 期间的 live `config.toml`。如果后续 restore
/// 以这个 live 文件为底做合并，表内的 `PROXY_MANAGED` 不能继续留在恢复后的
/// 第三方 provider 配置里。
fn codex_provider_table_has_proxy_placeholder(item: &Item) -> bool {
    item.as_table_like()
        .and_then(|table| table.get("experimental_bearer_token"))
        .and_then(|token| token.as_str())
        == Some(CODEX_PROXY_AUTH_PLACEHOLDER)
}

/// 判断 URL 是否指向本机代理地址。
///
/// 这里不依赖 `proxy.rs` 的运行态端口，只识别接管写入时会出现的本机回环地址。
/// 该判断只用于清理 takeover 残留，不能把用户配置的真实第三方 URL 当成可删除字段。
fn codex_base_url_is_local_proxy(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let Some((_, rest)) = lower.split_once("://") else {
        return false;
    };
    rest.starts_with("127.")
        || rest.starts_with("localhost")
        || rest.starts_with("0.0.0.0")
        || rest.starts_with("[::1]")
        || rest.starts_with("[::]")
        || rest.starts_with("::1")
        || rest.starts_with("::")
}

/// 判断同名 provider 表是否仍像接管期间生成的临时代理表。
///
/// 恢复 provider 备份时，live config 可能还是接管态：同名表里有本地
/// `base_url` 或 `PROXY_MANAGED` token。此时不能做“provider 键优先”的
/// 递归合并，否则备份没有声明的接管字段会被保留下来并继续劫持请求。
fn codex_provider_table_has_takeover_artifact(item: &Item) -> bool {
    item.as_table_like().is_some_and(|table| {
        codex_provider_table_has_proxy_placeholder(item)
            || table
                .get("base_url")
                .and_then(|url| url.as_str())
                .is_some_and(codex_base_url_is_local_proxy)
    })
}

pub(crate) fn codex_provider_table_has_custom_history_alias_marker(item: &Item) -> bool {
    let Some(headers) = item
        .as_table_like()
        .and_then(|table| table.get("http_headers"))
    else {
        return false;
    };
    headers
        .as_inline_table()
        .and_then(|table| table.get(CODEX_CUSTOM_HISTORY_ALIAS_HEADER))
        .and_then(toml_edit::Value::as_str)
        .or_else(|| {
            headers
                .as_table()
                .and_then(|table| table.get(CODEX_CUSTOM_HISTORY_ALIAS_HEADER))
                .and_then(Item::as_str)
        })
        == Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
}

fn mark_codex_custom_history_proxy_alias(item: &mut Item) -> Result<(), AppError> {
    let provider = item.as_table_mut().ok_or_else(|| {
        AppError::Message(
            "Cannot mark Codex custom history compatibility alias: Provider is not a table"
                .to_string(),
        )
    })?;
    match provider.get_mut("http_headers") {
        Some(headers) => {
            if let Some(inline) = headers.as_inline_table_mut() {
                inline.insert(
                    CODEX_CUSTOM_HISTORY_ALIAS_HEADER,
                    toml_edit::Value::from(CC_SWITCH_CODEX_MODEL_PROVIDER_ID),
                );
            } else if let Some(table) = headers.as_table_mut() {
                table[CODEX_CUSTOM_HISTORY_ALIAS_HEADER] =
                    toml_edit::value(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
            } else {
                return Err(AppError::Message(
                    "Cannot mark Codex custom history compatibility alias: http_headers is not a table"
                        .to_string(),
                ));
            }
        }
        None => {
            let mut headers = toml_edit::InlineTable::new();
            headers.insert(
                CODEX_CUSTOM_HISTORY_ALIAS_HEADER,
                toml_edit::Value::from(CC_SWITCH_CODEX_MODEL_PROVIDER_ID),
            );
            provider["http_headers"] = Item::Value(toml_edit::Value::InlineTable(headers));
        }
    }
    Ok(())
}

/// Keep the historical CCSM `custom` session bucket resolvable while another
/// managed takeover Provider is active. Old third-party and unified-history
/// tasks persist this Provider id and Codex validates it before sending a
/// request, so a local alias must coexist with the newer Router/official id.
///
/// A user-owned remote `custom` table is never replaced. Only a missing table
/// or a table already proven to be a CCSM local takeover artifact can be owned
/// by this compatibility projection.
pub(crate) fn install_codex_custom_history_proxy_alias(
    providers: &mut toml_edit::Table,
    source_provider_id: &str,
) -> Result<(), AppError> {
    if source_provider_id.eq_ignore_ascii_case(CC_SWITCH_CODEX_MODEL_PROVIDER_ID) {
        return Ok(());
    }
    let should_install = providers
        .get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
        .is_none_or(codex_provider_table_has_custom_history_alias_marker);
    if !should_install {
        return Ok(());
    }
    let mut source = providers.get(source_provider_id).cloned().ok_or_else(|| {
        AppError::Message(format!(
            "Cannot create Codex custom history compatibility alias: source Provider `{source_provider_id}` is missing"
        ))
    })?;
    mark_codex_custom_history_proxy_alias(&mut source)?;
    providers.insert(CC_SWITCH_CODEX_MODEL_PROVIDER_ID, source);
    Ok(())
}

fn remove_codex_custom_history_proxy_alias(doc: &mut DocumentMut) {
    let should_remove_container = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .map(|providers| {
            if providers
                .get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
                .is_some_and(codex_provider_table_has_custom_history_alias_marker)
            {
                providers.remove(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
            }
            providers.is_empty()
        })
        .unwrap_or(false);
    if should_remove_container {
        doc.as_table_mut().remove("model_providers");
    }
}

/// 移除目标 provider 不再使用的 CC Switch 自有 provider 表。
///
/// 参数：
/// - `live_doc`：当前 live `config.toml` 解析结果，可能仍处于 takeover 状态。
/// - `provider_doc`：即将写回的目标 provider 配置。
///
/// 副作用：直接修改 `live_doc`，只清理 `custom`/`codex_model_router_v2` 这类
/// CC Switch 生成表中的陈旧接管内容，保留用户其它 provider 表。
fn remove_stale_cc_switch_model_provider_sections(
    live_doc: &mut DocumentMut,
    provider_doc: &DocumentMut,
) {
    let target_provider = active_codex_model_provider_id(provider_doc);
    let should_remove_container = live_doc
        .get_mut("model_providers")
        .and_then(|item| item.as_table_like_mut())
        .map(|providers| {
            for provider_id in [
                CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
                CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID,
            ] {
                if target_provider
                    .as_deref()
                    .is_some_and(|target| target.eq_ignore_ascii_case(provider_id))
                {
                    continue;
                }

                let should_remove = providers.get(provider_id).is_some_and(|item| {
                    provider_id == CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID
                        || codex_provider_table_has_proxy_placeholder(item)
                        || codex_provider_table_has_custom_history_alias_marker(item)
                });
                if should_remove {
                    providers.remove(provider_id);
                }
            }

            providers.is_empty()
        })
        .unwrap_or(false);

    if should_remove_container {
        live_doc.as_table_mut().remove("model_providers");
    }
}

// provider 未声明的私有字段不能沿用 live 里的旧值，否则 official 会残留 router。
fn remove_codex_provider_owned_fields_missing_from_provider(
    live_doc: &mut DocumentMut,
    provider_doc: &DocumentMut,
) {
    let provider_model_provider = active_codex_model_provider_id(provider_doc);
    if provider_doc.get("model_provider").is_none()
        || provider_model_provider
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(CODEX_OPENAI_MODEL_PROVIDER_ID))
    {
        remove_active_custom_codex_model_provider_section(live_doc);
    }

    for key in ["model", "model_provider"] {
        if provider_doc.get(key).is_none() {
            live_doc.as_table_mut().remove(key);
        }
    }

    if provider_doc.get("openai_base_url").is_none() {
        live_doc.as_table_mut().remove("openai_base_url");
    }
    if provider_doc.get("base_url").is_none() {
        live_doc.as_table_mut().remove("base_url");
    }
    if provider_doc.get("wire_api").is_none() {
        live_doc.as_table_mut().remove("wire_api");
    }
    if provider_doc.get("model_catalog_json").is_none() {
        remove_cc_switch_model_catalog_json_if_stale(live_doc);
    }

    if provider_doc.get("experimental_bearer_token").is_none() {
        live_doc.as_table_mut().remove("experimental_bearer_token");
    }

    remove_stale_cc_switch_model_provider_sections(live_doc, provider_doc);
}

// 空 official provider 配置表示回到 Codex 默认 provider，同时保留用户全局配置。
fn strip_codex_provider_owned_fields_from_live(live_config_text: &str) -> Result<String, AppError> {
    if live_config_text.trim().is_empty() {
        return Ok(String::new());
    }

    let mut live_doc = live_config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid live Codex config.toml: {e}")))?;

    remove_active_custom_codex_model_provider_section(&mut live_doc);
    remove_codex_custom_history_proxy_alias(&mut live_doc);
    for key in [
        "model",
        "model_provider",
        "openai_base_url",
        "base_url",
        "wire_api",
        "experimental_bearer_token",
    ] {
        live_doc.as_table_mut().remove(key);
    }
    remove_cc_switch_model_catalog_json_if_stale(&mut live_doc);

    Ok(live_doc.to_string())
}

/// 把 live Codex 配置恢复到内建 `openai` provider，同时保留用户全局配置。
///
/// 该转换只删除 CCSwitchMulti/provider 拥有的模型、端点、令牌与目录字段，
/// 不触碰 OAuth `auth.json`，也不覆盖 MCP、memories、projects 或插件配置。
fn force_builtin_openai_provider_in_config_text(
    live_config_text: &str,
) -> Result<String, AppError> {
    let stripped = strip_codex_provider_owned_fields_from_live(live_config_text)?;
    let mut doc = if stripped.trim().is_empty() {
        DocumentMut::new()
    } else {
        stripped
            .parse::<DocumentMut>()
            .map_err(|e| AppError::Message(format!("Invalid live Codex config.toml: {e}")))?
    };
    doc["model_provider"] = toml_edit::value(CODEX_OPENAI_MODEL_PROVIDER_ID);
    Ok(doc.to_string())
}

/// Remove an active CCSwitchMulti Router projection during last-resort takeover cleanup.
///
/// A Router table is one unit: its local endpoint, auth facade, model/catalog selection and
/// local-only headers cannot remain independently after takeover is detached. Non-Router
/// configurations are returned unchanged so this recovery path cannot erase user providers.
pub fn remove_codex_multirouter_proxy_route(config_text: &str) -> Result<String, AppError> {
    let doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    if !codex_document_uses_multi_router(&doc) {
        return Ok(config_text.to_string());
    }
    force_builtin_openai_provider_in_config_text(config_text)
}

/// 将当前 `config.toml` 原子切回 Codex 内建 `openai` provider。
pub fn force_codex_builtin_openai_live_provider() -> Result<(), AppError> {
    reconcile_codex_live_config_atomic(force_builtin_openai_provider_in_config_text).map(|_| ())
}

/// Codex Desktop filters every model's reasoning efforts through its hidden
/// `desktop.enabled-reasoning-efforts` list, whose built-in default omits
/// `max`. A managed catalog that declares `max` therefore loses it in the
/// native picker again on every `model/list` refetch. Keep Codex's default
/// floor plus `max` on every managed live write and guardian repair; a user's
/// extra entries are preserved and never removed.
const CODEX_DESKTOP_REASONING_EFFORTS_KEY: &str = "enabled-reasoning-efforts";
const CODEX_DESKTOP_REASONING_EFFORT_FLOOR: [&str; 7] = [
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// Whether the live `desktop.enabled-reasoning-efforts` list already covers the
/// floor. Unparseable or missing values count as incomplete.
pub(crate) fn codex_desktop_reasoning_efforts_complete(config_text: &str) -> bool {
    config_text
        .parse::<DocumentMut>()
        .map(|doc| missing_codex_desktop_reasoning_efforts(&doc).is_empty())
        .unwrap_or(false)
}

/// Add the floor to a live config text. Returns the input unchanged when
/// nothing is missing, so callers can skip a write.
pub(crate) fn ensure_codex_desktop_reasoning_efforts(
    config_text: &str,
) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    if !apply_codex_desktop_reasoning_efforts(&mut doc) {
        return Ok(config_text.to_string());
    }
    Ok(doc.to_string())
}

fn missing_codex_desktop_reasoning_efforts(doc: &DocumentMut) -> Vec<&'static str> {
    let existing = codex_desktop_reasoning_efforts(doc).unwrap_or_default();
    CODEX_DESKTOP_REASONING_EFFORT_FLOOR
        .iter()
        .copied()
        .filter(|effort| !existing.iter().any(|value| value.as_str() == *effort))
        .collect()
}

fn codex_desktop_reasoning_efforts(doc: &DocumentMut) -> Option<Vec<String>> {
    doc.get("desktop")?
        .get(CODEX_DESKTOP_REASONING_EFFORTS_KEY)?
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
}

/// Returns whether the document changed. Existing entries keep their order and
/// any extra values; missing floor entries are appended in floor order. A
/// missing or malformed list is replaced by the floor.
fn apply_codex_desktop_reasoning_efforts(doc: &mut DocumentMut) -> bool {
    let Some(existing) = codex_desktop_reasoning_efforts(doc) else {
        return write_codex_desktop_reasoning_efforts(
            doc,
            CODEX_DESKTOP_REASONING_EFFORT_FLOOR
                .map(str::to_string)
                .to_vec(),
        );
    };
    let missing = missing_codex_desktop_reasoning_efforts(doc);
    if missing.is_empty() {
        return false;
    }
    let merged = existing
        .into_iter()
        .chain(missing.into_iter().map(str::to_string))
        .collect::<Vec<_>>();
    write_codex_desktop_reasoning_efforts(doc, merged)
}

fn write_codex_desktop_reasoning_efforts(doc: &mut DocumentMut, efforts: Vec<String>) -> bool {
    if doc.get("desktop").is_none() {
        doc["desktop"] = toml_edit::table();
    }
    let Some(desktop) = doc.get_mut("desktop").and_then(Item::as_table_like_mut) else {
        return false;
    };
    let efforts = efforts
        .into_iter()
        .map(toml_edit::Value::from)
        .collect::<toml_edit::Array>();
    desktop.insert(
        CODEX_DESKTOP_REASONING_EFFORTS_KEY,
        toml_edit::value(efforts),
    );
    true
}

/// Overlay the active route and model settings on the live native config.
/// Other settings in provider snapshots are defaults, not edits to live config.
pub(crate) fn merge_codex_provider_config_texts(
    live_config_text: &str,
    provider_config_text: &str,
) -> Result<String, AppError> {
    let merged = merge_codex_provider_config_texts_preserving_desktop_settings(
        live_config_text,
        provider_config_text,
    )?;
    ensure_codex_desktop_reasoning_efforts(&merged)
}

/// Merge a raw backup without applying managed Desktop picker defaults.
pub(crate) fn merge_codex_provider_config_texts_preserving_desktop_settings(
    live_config_text: &str,
    provider_config_text: &str,
) -> Result<String, AppError> {
    merge_codex_provider_config(
        live_config_text,
        provider_config_text,
        CodexProviderConfigMerge::Direct,
    )
}

/// Proxy hot switches replace the routing table map and apply effective
/// MCP definitions. Other native settings have the same precedence as direct
/// provider switches.
pub(crate) fn merge_codex_proxy_switch_config(
    live_config_text: &str,
    provider_config_text: &str,
) -> Result<String, AppError> {
    merge_codex_provider_config(
        live_config_text,
        provider_config_text,
        CodexProviderConfigMerge::ProxySwitch,
    )
}

/// An empty Official snapshot selects the built-in route, not the old target.
pub(crate) fn merge_codex_proxy_switch_to_default_official_config(
    live_config_text: &str,
) -> Result<String, AppError> {
    merge_codex_provider_config(
        live_config_text,
        "",
        CodexProviderConfigMerge::ProxySwitchDefaultOfficial,
    )
}

#[derive(Clone, Copy)]
enum CodexProviderConfigMerge {
    Direct,
    ProxySwitch,
    ProxySwitchDefaultOfficial,
}

fn merge_codex_provider_config(
    live_config_text: &str,
    provider_config_text: &str,
    kind: CodexProviderConfigMerge,
) -> Result<String, AppError> {
    let live_config_text = normalize_codex_config_text_for_live_read(live_config_text)?;
    let provider_config_text = normalize_codex_config_text_for_live_read(provider_config_text)?;

    if provider_config_text.trim().is_empty() {
        match kind {
            CodexProviderConfigMerge::Direct => {
                return strip_codex_provider_owned_fields_from_live(&live_config_text);
            }
            CodexProviderConfigMerge::ProxySwitch => return Ok(live_config_text),
            // Process the empty document as a real target, clearing inherited
            // inference routing but keeping a safe native OpenAI catalog override.
            CodexProviderConfigMerge::ProxySwitchDefaultOfficial => {}
        }
    }

    let mut provider_doc = if provider_config_text.trim().is_empty()
        && matches!(kind, CodexProviderConfigMerge::ProxySwitchDefaultOfficial)
    {
        DocumentMut::new()
    } else {
        provider_config_text
            .parse::<DocumentMut>()
            .map_err(|e| AppError::Message(format!("Invalid provider Codex config.toml: {e}")))?
    };
    reject_legacy_codex_gcp_provider(&provider_doc)?;
    // The Router's catalog owns per-model windows; discard global overrides
    // from either the incoming provider snapshot or the live file.
    let is_router = codex_document_uses_multi_router(&provider_doc);
    if is_router {
        remove_multi_router_context_overrides(&mut provider_doc);
    }
    if live_config_text.trim().is_empty() {
        return Ok(provider_doc.to_string());
    }

    let mut live_doc = live_config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid live Codex config.toml: {e}")))?;
    remove_codex_provider_owned_fields_missing_from_provider(&mut live_doc, &provider_doc);
    merge_codex_provider_preferences(&mut live_doc, &provider_doc, |_| true);
    // The empty-catalog marker is an owned projection field outside TOML keys.
    // Copy it from the incoming snapshot or remove a stale live marker.
    synchronize_codex_empty_catalog_revision_marker(&mut live_doc, &provider_doc);
    if is_router {
        remove_multi_router_context_overrides(&mut live_doc);
    }
    if !matches!(kind, CodexProviderConfigMerge::Direct) {
        if let (Some(target), Some(source)) = (
            live_doc.get_mut("mcp_servers"),
            provider_doc.get("mcp_servers"),
        ) {
            merge_codex_toml_item_prefer_provider(target, source);
        }
        replace_codex_proxy_provider_tables(&mut live_doc, &provider_doc);
        return Ok(live_doc.to_string());
    }

    // The built-in OpenAI provider can have a native catalog override even
    // when the source relies on implicit model_provider selection.
    let provider_id = active_codex_model_provider_id(&provider_doc);
    let provider_id = provider_id
        .as_deref()
        .unwrap_or(CODEX_OPENAI_MODEL_PROVIDER_ID);
    if let Some(provider_item) = provider_doc
        .get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|table| table.get(provider_id))
        .cloned()
    {
        if live_doc.get("model_providers").is_none() {
            live_doc["model_providers"] = toml_edit::table();
        }
        if let Some(live_providers) = live_doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
        {
            match live_providers.get_mut(provider_id) {
                Some(live_item)
                    if provider_id == CODEX_OPENAI_MODEL_PROVIDER_ID
                        && codex_builtin_openai_catalog_override(live_item)
                        && codex_builtin_openai_catalog_override(&provider_item) =>
                {
                    merge_missing_codex_toml_item(live_item, &provider_item);
                }
                Some(live_item) if !codex_provider_table_has_takeover_artifact(live_item) => {
                    remove_inherited_codex_provider_fields(live_item, &provider_item);
                    merge_codex_toml_item_prefer_provider(live_item, &provider_item);
                }
                _ => {
                    live_providers.insert(provider_id, provider_item);
                }
            }
        }
    }

    Ok(live_doc.to_string())
}

fn replace_codex_proxy_provider_tables(live: &mut DocumentMut, provider: &DocumentMut) {
    let openai = live
        .remove("model_providers")
        .and_then(|providers| providers.get(CODEX_OPENAI_MODEL_PROVIDER_ID).cloned())
        .filter(codex_builtin_openai_catalog_override);
    if let Some(providers) = provider.get("model_providers") {
        live.insert("model_providers", providers.clone());
    }
    if let Some(mut openai) = openai {
        let providers = live
            .entry("model_providers")
            .or_insert_with(toml_edit::table);
        if let Some(providers) = providers.as_table_like_mut() {
            match providers.get(CODEX_OPENAI_MODEL_PROVIDER_ID) {
                Some(target) if codex_builtin_openai_catalog_override(target) => {
                    merge_missing_codex_toml_item(&mut openai, target);
                }
                Some(_) => return,
                None => {}
            }
            providers.insert(CODEX_OPENAI_MODEL_PROVIDER_ID, openai);
        }
    }
}

fn reject_legacy_codex_gcp_provider(doc: &DocumentMut) -> Result<(), AppError> {
    if active_codex_model_provider_id(doc).as_deref() != Some(CODEX_GCP_MODEL_PROVIDER_ID) {
        return Ok(());
    }
    let Some(provider) = doc
        .get("model_providers")
        .and_then(|providers| providers.get(CODEX_GCP_MODEL_PROVIDER_ID))
        .and_then(Item::as_table_like)
    else {
        return Ok(());
    };
    // These fields identify a non-default custom provider, not a supported
    // native GCP override. Do not rename or mutate a saved provider or profile.
    let custom = [
        "env_key",
        "experimental_bearer_token",
        "aws",
        "gateway_oauth",
    ]
    .iter()
    .any(|key| provider.contains_key(key))
        || provider.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
        || provider
            .get("name")
            .and_then(Item::as_str)
            .is_some_and(|name| !name.is_empty() && name != "Google Cloud Vertex AI");
    if custom {
        return Err(AppError::Config(
            "Codex reserves the provider ID 'gcp' for Google Cloud Vertex AI. For a custom relay, rename both model_provider and model_providers.gcp to an unused provider ID in the saved provider TOML.".to_string(),
        ));
    }
    Ok(())
}

fn remove_inherited_codex_provider_fields(live: &mut Item, provider: &Item) {
    let (Some(live), Some(provider)) = (live.as_table_like_mut(), provider.as_table_like()) else {
        return;
    };
    // Inline models are a projection of the incoming provider catalog.
    if !provider.contains_key("models") {
        live.remove("models");
    }
    // Codex sends the active provider's credentials to its usage endpoint.
    // Never retain a previous provider's endpoint when IDs are reused.
    if !provider.contains_key("usage_url") {
        live.remove("usage_url");
    }
    let gateway_authorization = codex_gateway_oauth_owns_authorization(provider);
    let replaces_auth = ["auth", "aws", "env_key", "experimental_bearer_token"]
        .iter()
        .any(|key| provider.contains_key(key))
        || provider.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
        || gateway_authorization;
    if replaces_auth {
        // Auth belongs to the incoming route. Do not mix fields from two
        // mechanisms or inherit nested options from an old auth command.
        for key in [
            "env_key",
            "env_key_instructions",
            "requires_openai_auth",
            "experimental_bearer_token",
            "auth",
            "aws",
        ] {
            live.remove(key);
        }
        if codex_gateway_oauth_owns_authorization(live) {
            live.remove("gateway_oauth");
        }
    }
    if provider.contains_key("gateway_oauth") {
        live.remove("gateway_oauth");
    }
    if !gateway_authorization {
        return;
    }
    for key in ["http_headers", "env_http_headers"] {
        if let Some(headers) = live.get_mut(key).and_then(Item::as_table_like_mut) {
            let authorization = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(name, _)| name.to_owned())
                .collect::<Vec<_>>();
            for header in authorization {
                headers.remove(&header);
            }
        }
    }
}

fn merge_codex_provider_preferences(
    live_doc: &mut DocumentMut,
    provider_doc: &DocumentMut,
    include: impl Fn(&str) -> bool,
) {
    for (key, item) in provider_doc.as_table().iter() {
        // Profiles are native configuration selectors, not provider route
        // preferences. Never import a saved provider's legacy selector or
        // profile table during a switch; explicit Common Config edits still
        // write them intentionally and native validation can report them.
        if matches!(key, "model_providers" | "profile" | "profiles") || !include(key) {
            continue;
        }
        if codex_provider_owns_root_setting(key) {
            live_doc[key] = item.clone();
            continue;
        }
        match live_doc.as_table_mut().get_mut(key) {
            Some(live_item) => merge_missing_codex_toml_item(live_item, item),
            None => {
                live_doc.as_table_mut().insert(key, item.clone());
            }
        }
    }
}

/// 读取当前 live 配置，并把 provider 配置叠加进去。
pub(crate) fn merge_codex_provider_config_with_live(config_text: &str) -> Result<String, AppError> {
    let live_config = read_codex_config_text()?;
    merge_codex_provider_config_texts(&live_config, config_text)
}

pub(crate) fn merge_codex_provider_config_for_context(
    live: &str,
    provider_config: &str,
    is_official: bool,
) -> Result<String, AppError> {
    let merged = merge_codex_provider_config_texts(live, provider_config)?;
    official_catalog_context_config_for_live(&merged, provider_config, is_official)
}

pub(crate) fn official_catalog_context_config_for_live(
    config: &str,
    provider_config: &str,
    is_official: bool,
) -> Result<String, AppError> {
    if !is_official {
        return Ok(config.to_string());
    }
    let provider_doc = provider_config
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let owns_catalog = provider_doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(codex_model_catalog_path_is_cc_switch_owned);
    if !owns_catalog {
        return Ok(config.to_string());
    }
    // Remove both source and stale live overrides only when this provider owns
    // the projected catalog. Native Codex must use each model's own window.
    let mut doc = config
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    remove_multi_router_context_overrides(&mut doc);
    Ok(doc.to_string())
}

/// Live official catalogs own per-model windows. Preserve the provider's
/// original global preferences when normalized live config is stored back.
pub(crate) fn codex_context_config_for_storage(
    config: &str,
    provider: &Provider,
) -> Result<String, AppError> {
    if !codex_provider_record_is_official(provider) {
        return Ok(config.to_string());
    }
    let mut live_doc = config
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let owns_catalog = live_doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(codex_model_catalog_path_is_cc_switch_owned);
    if !owns_catalog {
        return Ok(config.to_string());
    }
    let source_doc = provider
        .settings_config
        .get("config")
        .and_then(Value::as_str)
        .unwrap_or("")
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid provider Codex config.toml: {e}")))?;
    for field in ["model_context_window", "model_auto_compact_token_limit"] {
        if let Some(value) = source_doc.get(field) {
            live_doc.insert(field, value.clone());
        } else {
            live_doc.remove(field);
        }
    }
    Ok(live_doc.to_string())
}

fn codex_context_projection(
    settings: &Value,
    category: Option<&str>,
    context_provider: Option<&Provider>,
) -> (Value, bool) {
    let is_official = context_provider
        .map(codex_provider_record_is_official)
        .unwrap_or(category == Some("official"));
    let mut effective_settings = settings.clone();
    if let Some(provider) = context_provider {
        crate::codex_context::apply_official_context_defaults(provider, &mut effective_settings);
    }
    (effective_settings, is_official)
}

pub(crate) fn write_codex_provider_live_with_catalog_and_provider_context(
    settings: &Value,
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
    profile: CodexCatalogToolProfile,
    provider_context: &ProviderClassificationContext,
    context_provider: Option<&Provider>,
) -> Result<(), AppError> {
    write_codex_provider_live_with_catalog(
        settings,
        category,
        auth,
        config_text,
        profile,
        Some(provider_context),
        context_provider,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_codex_provider_live_with_catalog_and_provider_context_and_projection_artifact(
    settings: &Value,
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
    profile: CodexCatalogToolProfile,
    provider_context: &ProviderClassificationContext,
    context_provider: Option<&Provider>,
    artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
) -> Result<(), AppError> {
    write_codex_provider_live_with_catalog(
        settings,
        category,
        auth,
        config_text,
        profile,
        Some(provider_context),
        context_provider,
        Some(artifact),
        None,
    )
}

pub(crate) fn write_codex_provider_live_with_catalog_without_provider_context(
    settings: &Value,
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
    profile: CodexCatalogToolProfile,
    context_provider: Option<&Provider>,
) -> Result<(), AppError> {
    write_codex_provider_live_with_catalog(
        settings,
        category,
        auth,
        config_text,
        profile,
        None,
        context_provider,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_codex_provider_live_with_catalog(
    settings: &Value,
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
    profile: CodexCatalogToolProfile,
    provider_context: Option<&ProviderClassificationContext>,
    context_provider: Option<&Provider>,
    artifact: Option<&crate::codex_multirouter::projection::CodexRoutingProjectionArtifact>,
    common_edit: Option<&crate::services::provider::CodexCommonConfigEdit>,
) -> Result<(), AppError> {
    let (effective_settings, is_official) =
        codex_context_projection(settings, category, context_provider);
    let unified = unified_official_codex_config(category, config_text)?;
    let auth_to_write = codex_provider_live_auth_to_write(category, auth);
    let Some(provider_config) = unified.as_deref().or(config_text) else {
        let Some(edit) = common_edit else {
            return write_codex_live_for_provider_with_context(category, auth, None, is_official);
        };
        // Preserve the config-less provider's native route and catalog. This
        // is an edit of the locked live document, not a route re-projection.
        return reconcile_codex_live_with_auth_atomic(auth_to_write, |live| {
            if auth_to_write.is_some() {
                edit.apply_without_mcp(live)
            } else {
                edit.apply_without_mcp(&prepare_codex_provider_live_config(auth, live)?)
            }
        })
        .map(|_| ());
    };
    let logical_provider = artifact
        .map(|artifact| artifact.router_provider_id.as_str())
        .or_else(|| context_provider.map(|provider| provider.id.as_str()));
    reconcile_codex_catalog_plan(
        &effective_settings,
        provider_context,
        true,
        auth_to_write,
        |live| {
            let candidate = prepare_codex_provider_catalog_candidate(
                live,
                provider_config,
                auth,
                auth_to_write.is_some(),
            )?;
            let candidate = match common_edit {
                Some(edit) => edit.apply_without_mcp(&candidate)?,
                None => candidate,
            };
            plan_codex_config_with_model_catalog(
                &effective_settings,
                &candidate,
                profile,
                provider_context,
                artifact,
                CodexCatalogOwner {
                    logical_provider,
                    is_official,
                },
            )
        },
    )
    .map(|_| ())
}

/// Extract a provider-scoped `experimental_bearer_token` from Codex `config.toml`.
///
/// Mobile compat: third-party providers may store the API key inside
/// `[model_providers.<id>].experimental_bearer_token` while keeping the
/// user's ChatGPT login cache intact in `auth.json`. Falls back to the
/// top-level `experimental_bearer_token` when no active model provider is set.
pub fn extract_codex_experimental_bearer_token(config_text: &str) -> Option<String> {
    if !config_text.contains("experimental_bearer_token") {
        return None;
    }
    let doc = config_text.parse::<DocumentMut>().ok()?;
    let provider_id = active_codex_model_provider_id(&doc);

    let top_level_token = || {
        doc.get("experimental_bearer_token")
            .and_then(|item| item.as_str())
    };
    let token = match provider_id.as_deref() {
        Some(CODEX_GCP_MODEL_PROVIDER_ID) => None,
        Some(id) if is_custom_codex_model_provider_id(id) => doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|table| table.get(id))
            .and_then(Item::as_table_like)
            .and_then(|table| table.get("experimental_bearer_token"))
            .and_then(|item| item.as_str())
            .or_else(top_level_token),
        Some(_) => top_level_token(),
        None => top_level_token(),
    };

    token
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

fn codex_provider_table_falls_back_to_official_auth(table: &dyn toml_edit::TableLike) -> bool {
    table
        .get("requires_openai_auth")
        .and_then(|item| item.as_bool())
        .unwrap_or(false)
        && table.get("env_key").is_none()
        && table.get("experimental_bearer_token").is_none()
        && table.get("auth").is_none()
        && table.get("aws").is_none()
        && !codex_gateway_oauth_owns_authorization(table)
}

fn codex_header_table_declares_authorization(item: Option<&toml_edit::Item>) -> bool {
    item.and_then(|item| item.as_table_like())
        .is_some_and(|headers| {
            headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("authorization"))
        })
}

fn codex_gateway_oauth_owns_authorization(table: &dyn TableLike) -> bool {
    let Some(gateway) = table.get("gateway_oauth").and_then(Item::as_table_like) else {
        return false;
    };
    // With no explicit delivery Codex sends the gateway token in Authorization.
    // A custom header or cookie can coexist with the provider's own bearer token.
    match gateway.get("delivery") {
        None => true,
        Some(delivery) => delivery.as_table_like().is_some_and(|delivery| {
            delivery.get("kind").and_then(Item::as_str) == Some("header")
                && delivery
                    .get("name")
                    .and_then(Item::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("authorization"))
        }),
    }
}

fn codex_provider_table_blocks_bearer_injection(table: &dyn toml_edit::TableLike) -> bool {
    let requires_openai_auth = table
        .get("requires_openai_auth")
        .and_then(|item| item.as_bool())
        .unwrap_or(false);
    table.get("env_key").is_some()
        || table.get("auth").is_some()
        || table.get("aws").is_some()
        || codex_gateway_oauth_owns_authorization(table)
        || (!requires_openai_auth
            && (codex_header_table_declares_authorization(table.get("http_headers"))
                || codex_header_table_declares_authorization(table.get("env_http_headers"))))
}

const CODEX_MIGRATED_PROVIDER_ID: &str = "cc-switch";
const CODEX_STALE_RESERVED_TABLE_IDS: &[&str] = &["openai", "ollama", "lmstudio"];

/// Recent Codex permits a catalog-only overlay on built-in OpenAI. Leave URL
/// validation to Codex; this distinguishes a native preference from a legacy
/// table that overrides OpenAI's inference endpoint or credentials.
pub(crate) fn codex_builtin_openai_catalog_override(item: &Item) -> bool {
    item.as_table_like().is_some_and(|table| {
        table
            .iter()
            .all(|(key, value)| key == "model_catalog_url" && value.as_str().is_some())
    })
}

pub(crate) fn is_stale_codex_builtin_provider_override(id: &str, item: &Item) -> bool {
    CODEX_STALE_RESERVED_TABLE_IDS.contains(&id)
        && item.as_table_like().is_some()
        && (id != CODEX_OPENAI_MODEL_PROVIDER_ID || !codex_builtin_openai_catalog_override(item))
}

fn first_free_codex_migrated_provider_id(providers: Option<&dyn toml_edit::TableLike>) -> String {
    let mut candidate = CODEX_MIGRATED_PROVIDER_ID.to_string();
    let mut suffix = 2usize;
    while providers.is_some_and(|table| table.get(&candidate).is_some()) {
        candidate = format!("{CODEX_MIGRATED_PROVIDER_ID}-{suffix}");
        suffix += 1;
    }
    candidate
}

/// Rename stale overrides of Codex built-ins without losing their contents.
/// Codex rejects inference overrides on these built-ins. Only routes that cannot
/// fall through to the preserved official `auth.json` follow the new ID.
fn migrate_stale_reserved_codex_provider_tables(
    config_text: &str,
    has_injectable_token: bool,
) -> Result<Option<String>, AppError> {
    if !config_text.contains("model_providers") {
        return Ok(None);
    }
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let stale_ids: Vec<&str> = CODEX_STALE_RESERVED_TABLE_IDS
        .iter()
        .copied()
        .filter(|id| {
            doc.get("model_providers")
                .and_then(|item| item.as_table_like())
                .and_then(|providers| providers.get(id))
                .is_some_and(|item| is_stale_codex_builtin_provider_override(id, item))
        })
        .collect();
    if stale_ids.is_empty() {
        return Ok(None);
    }

    for stale_id in stale_ids {
        let migrated_id = first_free_codex_migrated_provider_id(
            doc.get("model_providers")
                .and_then(|item| item.as_table_like()),
        );
        let table_is_active = match active_codex_model_provider_id(&doc) {
            None => stale_id == CODEX_OPENAI_MODEL_PROVIDER_ID,
            Some(active) => active == stale_id,
        };
        let Some(providers) = doc
            .get_mut("model_providers")
            .and_then(|item| item.as_table_like_mut())
        else {
            return Ok(None);
        };
        let Some(mut stale_item) = providers.remove(stale_id) else {
            continue;
        };
        let mut falls_back_to_official_auth = false;
        if let Some(table) = stale_item.as_table_like_mut() {
            if table.get("wire_api").and_then(|item| item.as_str()) != Some("responses") {
                table.insert("wire_api", toml_edit::value("responses"));
            }
            if table
                .get("name")
                .and_then(|item| item.as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .is_none()
            {
                table.insert("name", toml_edit::value("Custom"));
            }
            falls_back_to_official_auth = codex_provider_table_falls_back_to_official_auth(&*table);
        }
        providers.insert(&migrated_id, stale_item);

        if table_is_active && (has_injectable_token || !falls_back_to_official_auth) {
            doc["model_provider"] = toml_edit::value(migrated_id);
        }
    }

    Ok(Some(doc.to_string()))
}

fn set_codex_experimental_bearer_token(config_text: &str, token: &str) -> Result<String, AppError> {
    if config_text.trim().is_empty() {
        return Err(AppError::localized(
            "provider.codex.config.missing",
            "Codex 第三方供应商缺少 config.toml 配置，无法写入 bearer token",
            "Codex third-party provider is missing config.toml, cannot write bearer token",
        ));
    }

    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    let Some(provider_id) = active_codex_model_provider_id(&doc) else {
        doc["experimental_bearer_token"] = toml_edit::value(token);
        return Ok(doc.to_string());
    };

    if provider_id == CODEX_GCP_MODEL_PROVIDER_ID {
        // Native GCP owns its credential configuration. A switcher API key
        // is not a GCP credential and must not be projected at either scope.
        return Ok(config_text.to_string());
    }

    if !is_custom_codex_model_provider_id(&provider_id) {
        // Reserved Codex provider IDs are owned by the CLI. Keep third-party
        // bearer tokens at the top level so we do not shadow built-in tables.
        doc["experimental_bearer_token"] = toml_edit::value(token);
        return Ok(doc.to_string());
    }

    if let Some(model_providers) = doc
        .get_mut("model_providers")
        .and_then(|item| item.as_table_like_mut())
    {
        if let Some(provider_table) = model_providers
            .get_mut(provider_id.as_str())
            .and_then(|item| item.as_table_like_mut())
        {
            if codex_provider_table_blocks_bearer_injection(&*provider_table) {
                return Ok(doc.to_string());
            }
            provider_table.insert("experimental_bearer_token", toml_edit::value(token));
            return Ok(doc.to_string());
        }
    }

    doc["experimental_bearer_token"] = toml_edit::value(token);
    Ok(doc.to_string())
}

pub fn remove_codex_experimental_bearer_token_if(
    config_text: &str,
    predicate: impl Fn(&str) -> bool,
) -> Result<String, AppError> {
    if config_text.trim().is_empty() || !config_text.contains("experimental_bearer_token") {
        return Ok(config_text.to_string());
    }

    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    if let Some(provider_id) = active_codex_model_provider_id(&doc) {
        if let Some(provider_table) = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|table| table.get_mut(provider_id.as_str()))
            .and_then(Item::as_table_like_mut)
        {
            let should_remove = provider_table
                .get("experimental_bearer_token")
                .and_then(|item| item.as_str())
                .map(str::trim)
                .is_some_and(&predicate);
            if should_remove {
                provider_table.remove("experimental_bearer_token");
            }
        }
    }

    let should_remove_top_level = doc
        .get("experimental_bearer_token")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .is_some_and(&predicate);
    if should_remove_top_level {
        doc.as_table_mut().remove("experimental_bearer_token");
    }
    Ok(doc.to_string())
}

fn remove_codex_experimental_bearer_token(config_text: &str) -> Result<String, AppError> {
    remove_codex_experimental_bearer_token_if(config_text, |_| true)
}

/// Read the current Codex live settings as a `{ auth, config }` object.
///
/// Missing `auth.json` collapses to `{}` so a config-only third-party install
/// is still importable; both files missing is treated as "no live install".
/// A `config.toml` that exists but is empty is a valid state — e.g. the
/// official seed after stale-auth cleanup — and must stay readable.
pub fn read_codex_live_settings() -> Result<Value, AppError> {
    let auth_path = get_codex_auth_path();
    let auth_present = auth_path.exists();
    let auth: Value = if auth_present {
        read_json_file(&auth_path)?
    } else {
        json!({})
    };
    let cfg_text = read_and_validate_codex_config_text()?;
    if !auth_present && !get_codex_config_path().exists() {
        return Err(AppError::localized(
            "codex.live.missing",
            "Codex 配置文件不存在",
            "Codex configuration is missing",
        ));
    }
    Ok(json!({ "auth": auth, "config": cfg_text }))
}

/// `[model_providers.custom]` entry that makes an official (ChatGPT OAuth)
/// provider behave like Codex's built-in `openai` entry while running under
/// the shared custom id: `requires_openai_auth` routes auth to the ChatGPT
/// login in `auth.json` (base_url then defaults to the official Codex
/// backend), `name = "OpenAI"` keeps Codex's `is_openai()` feature gates
/// (web search, remote compaction), while the explicit capability flags restore
/// built-in defaults that custom entries otherwise lose.
pub(crate) fn codex_official_provider_table(
    base_url: Option<&str>,
    supports_websockets: bool,
) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    table["name"] = toml_edit::value("OpenAI");
    table["requires_openai_auth"] = toml_edit::value(true);
    table["supports_websockets"] = toml_edit::value(supports_websockets);
    table["supports_standalone_web_search"] = toml_edit::value(true);
    table["wire_api"] = toml_edit::value("responses");
    table["request_max_retries"] = toml_edit::value(CODEX_MANAGED_REQUEST_MAX_RETRIES as i64);
    table["stream_max_retries"] = toml_edit::value(CODEX_MANAGED_STREAM_MAX_RETRIES as i64);
    if let Some(base_url) = base_url {
        table["base_url"] = toml_edit::value(base_url.trim_end_matches('/'));
    }
    table
}

fn codex_unified_official_provider_table() -> toml_edit::Table {
    codex_official_provider_table(None, true)
}

fn remove_codex_proxy_placeholders_from_providers(providers: &mut toml_edit::Table) {
    for (_, item) in providers.iter_mut() {
        if let Some(table) = item.as_table_mut() {
            let should_remove = table
                .get("experimental_bearer_token")
                .and_then(|item| item.as_str())
                == Some(CODEX_PROXY_AUTH_PLACEHOLDER);
            if should_remove {
                table.remove("experimental_bearer_token");
            }
        } else if let Some(table) = item.as_inline_table_mut() {
            let should_remove = table
                .get("experimental_bearer_token")
                .and_then(|value| value.as_str())
                == Some(CODEX_PROXY_AUTH_PLACEHOLDER);
            if should_remove {
                table.remove("experimental_bearer_token");
            }
        }
    }
}

/// Project the built-in Codex official provider through the local proxy while
/// keeping authentication owned by Codex itself.
///
/// The resulting custom provider explicitly opts into OpenAI authentication,
/// so Codex forwards its existing ChatGPT login to the local `/responses`
/// endpoint.  No API key or bearer placeholder is written to `auth.json`.
pub fn apply_codex_official_proxy_route(
    config_text: &str,
    proxy_base_url: &str,
) -> Result<String, AppError> {
    apply_codex_official_proxy_route_with_system_proxy_policy(config_text, proxy_base_url, true)
}

pub fn apply_codex_official_proxy_route_with_system_proxy_policy(
    config_text: &str,
    proxy_base_url: &str,
    respect_system_proxy: bool,
) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    let proxy_base_url = proxy_base_url.trim_end_matches('/');
    let unified_history = crate::settings::unify_codex_session_history();

    // A third-party takeover may have left the proxy placeholder in config.toml.
    // The official route must use Codex's native OpenAI login instead.
    doc.as_table_mut().remove("experimental_bearer_token");

    let mut providers = match doc.as_table_mut().remove("model_providers") {
        Some(item) => item.into_table().map_err(|_| {
            AppError::Message(
                "Invalid Codex config.toml: model_providers must be a table".to_string(),
            )
        })?,
        None => {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            table
        }
    };

    // Clean only CC Switch's placeholder from every stale provider table. Real
    // user bearer tokens are preserved, as are all unrelated provider fields.
    remove_codex_proxy_placeholders_from_providers(&mut providers);

    // `cc-switch-official` was the legacy takeover bucket. Remove its table
    // during every new projection so it cannot compete with the active route.
    providers.remove(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID);

    if unified_history {
        if let Some(existing) = providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID) {
            let conflict = existing
                .as_table_like()
                .is_none_or(|table| !table_matches_codex_official_proxy_provider(table, None));
            if conflict {
                return Err(AppError::Message(
                    "Codex [model_providers.custom] is user-owned and conflicts with unified official history"
                        .to_string(),
                ));
            }
        }
        doc["model_provider"] = toml_edit::value(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
        doc.as_table_mut().remove("openai_base_url");
        providers.insert(
            CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
            toml_edit::Item::Table(codex_official_provider_table(Some(proxy_base_url), false)),
        );
    } else {
        // Built-in `openai` is the stable direct-history bucket. Omitting the
        // selector lets Codex use it while the top-level base URL enters CCSM.
        doc.as_table_mut().remove("model_provider");
        doc["openai_base_url"] = toml_edit::value(proxy_base_url);
        if providers
            .get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
            .is_some_and(codex_provider_table_has_custom_history_alias_marker)
        {
            providers.remove(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
        }
    }
    doc["model_providers"] = toml_edit::Item::Table(providers);
    set_codex_respect_system_proxy(&mut doc, respect_system_proxy)?;
    Ok(doc.to_string())
}

/// During CCSM takeover Codex must resolve the host's proxy policy itself.
/// This keeps requests to the local CCSM listener direct while allowing CCSM
/// to use its configured upstream proxy for internet egress.
pub fn ensure_codex_respect_system_proxy(doc: &mut DocumentMut) -> Result<(), AppError> {
    set_codex_respect_system_proxy(doc, true)
}

pub fn set_codex_respect_system_proxy(
    doc: &mut DocumentMut,
    enabled: bool,
) -> Result<(), AppError> {
    if doc.get("features").is_none() {
        doc["features"] = toml_edit::table();
    }
    let features = doc
        .get_mut("features")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| {
            AppError::Message("Invalid Codex config.toml: features must be a table".to_string())
        })?;
    if enabled {
        features.insert("respect_system_proxy", toml_edit::value(true));
    } else {
        features.remove("respect_system_proxy");
    }
    Ok(())
}

/// Whether a live Codex config is the official route projected by CC Switch.
pub fn codex_config_has_official_proxy_route(config_text: &str) -> bool {
    config_text.parse::<DocumentMut>().ok().is_some_and(|doc| {
        let active = doc.get("model_provider").and_then(Item::as_str);
        if active == Some(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID) {
            return true;
        }
        active == Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
            && doc
                .get("model_providers")
                .and_then(Item::as_table_like)
                .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .is_some_and(|item| {
                    item.as_table_like().is_some_and(|table| {
                        table_matches_codex_official_proxy_provider(table, None)
                    })
                })
            || matches!(active, Some("openai") | None)
                && doc
                    .get("openai_base_url")
                    .and_then(Item::as_str)
                    .is_some_and(codex_base_url_is_local_proxy)
    })
}

/// Whether the active Codex route is a CC Switch official route for the exact
/// configured proxy address. This address-aware check is used by takeover
/// detection; the shape-only helper above remains useful for stale backups.
pub fn codex_config_routes_official_to_proxy(config_text: &str, proxy_base_url: &str) -> bool {
    let Ok(doc) = config_text.parse::<DocumentMut>() else {
        return false;
    };
    let expected = proxy_base_url.trim_end_matches('/');
    match doc.get("model_provider").and_then(Item::as_str) {
        Some(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID) => doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID))
            .and_then(Item::as_table_like)
            .and_then(|table| table.get("base_url"))
            .and_then(Item::as_str)
            .is_some_and(|url| url.trim_end_matches('/') == expected),
        Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID) => doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
            .and_then(Item::as_table_like)
            .is_some_and(|table| {
                table_matches_codex_official_proxy_provider(table, Some(expected))
            }),
        Some("openai") | None => doc
            .get("openai_base_url")
            .and_then(Item::as_str)
            .is_some_and(|url| url.trim_end_matches('/') == expected),
        _ => false,
    }
}

/// Remove only the official takeover route owned by CC Switch. This is a
/// last-resort crash cleanup when no live backup or provider SSOT is usable.
pub fn remove_codex_official_proxy_route(config_text: &str) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let active = doc.get("model_provider").and_then(Item::as_str);
    let custom_owned = active == Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
        && doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
            .and_then(Item::as_table_like)
            .is_some_and(|table| table_matches_codex_official_proxy_provider(table, None));
    let legacy_owned = active == Some(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID);
    let builtin_owned = matches!(active, Some("openai") | None)
        && doc
            .get("openai_base_url")
            .and_then(Item::as_str)
            .is_some_and(codex_base_url_is_local_proxy);
    if !legacy_owned && !custom_owned && !builtin_owned {
        return Ok(config_text.to_string());
    }

    if legacy_owned || custom_owned || builtin_owned {
        doc.as_table_mut().remove("model_provider");
    }
    if doc
        .get("openai_base_url")
        .and_then(|item| item.as_str())
        .is_some_and(codex_base_url_is_local_proxy)
    {
        doc.as_table_mut().remove("openai_base_url");
    }
    if let Some(item) = doc.as_table_mut().remove("model_providers") {
        let mut providers = item.into_table().map_err(|_| {
            AppError::Message(
                "Invalid Codex config.toml: model_providers must be a table".to_string(),
            )
        })?;
        providers.remove(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID);
        if custom_owned {
            providers.remove(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
        }
        remove_codex_proxy_placeholders_from_providers(&mut providers);
        if providers
            .get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
            .is_some_and(codex_provider_table_has_custom_history_alias_marker)
        {
            providers.remove(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
        }
        if !providers.is_empty() {
            doc["model_providers"] = toml_edit::Item::Table(providers);
        }
    }
    Ok(doc.to_string())
}

fn table_matches_codex_unified_official_provider(table: &toml_edit::Table) -> bool {
    let field_count_matches_owned_shape = match table.len() {
        4 => table.get("supports_standalone_web_search").is_none(),
        5 => {
            table
                .get("supports_standalone_web_search")
                .and_then(|item| item.as_bool())
                == Some(true)
        }
        7 => {
            table
                .get("supports_standalone_web_search")
                .and_then(|item| item.as_bool())
                == Some(true)
                && table
                    .get("request_max_retries")
                    .and_then(|item| item.as_integer())
                    == Some(CODEX_MANAGED_REQUEST_MAX_RETRIES as i64)
                && table
                    .get("stream_max_retries")
                    .and_then(|item| item.as_integer())
                    == Some(CODEX_MANAGED_STREAM_MAX_RETRIES as i64)
        }
        _ => false,
    };

    field_count_matches_owned_shape
        && table.get("name").and_then(|item| item.as_str()) == Some("OpenAI")
        && table
            .get("requires_openai_auth")
            .and_then(|item| item.as_bool())
            == Some(true)
        && table
            .get("supports_websockets")
            .and_then(|item| item.as_bool())
            == Some(true)
        && table.get("wire_api").and_then(|item| item.as_str()) == Some("responses")
}

fn table_matches_codex_official_proxy_provider(
    table: &dyn TableLike,
    expected_base_url: Option<&str>,
) -> bool {
    let base_url = table.get("base_url").and_then(Item::as_str);
    let base_matches = match expected_base_url {
        Some(expected) => base_url.is_some_and(|url| url.trim_end_matches('/') == expected),
        None => base_url.is_some_and(codex_base_url_is_local_proxy),
    };
    base_matches
        && table.get("name").and_then(Item::as_str) == Some("OpenAI")
        && table.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
        && table.get("supports_websockets").and_then(Item::as_bool) == Some(false)
        && table.get("wire_api").and_then(Item::as_str) == Some("responses")
}

/// 统一 Codex 会话历史：把官方供应商的 live 配置改写为以共享的
/// `custom` model_provider 标识运行（认证仍走 `auth.json` 的 ChatGPT 登录），
/// 使开关开启后创建的官方会话与第三方会话共用同一个 resume 历史桶。
///
/// 两种情况拒绝注入、原样返回：
/// - 配置已有显式 `model_provider`：用户手工指定的路由不被覆盖；
/// - 配置已有形态不同的 `[model_providers.custom]` 表：设置 `model_provider`
///   会激活这张我们不认识的表（可能带第三方 base_url/token，会把 ChatGPT
///   OAuth 流量路由到错误后端），宁可让开关对该配置不生效。
pub fn inject_codex_unified_session_bucket(config_text: &str) -> Result<String, AppError> {
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    if doc.get("model_provider").is_some() {
        return Ok(config_text.to_string());
    }

    let existing_custom_conflicts = doc
        .get("model_providers")
        .and_then(|item| item.as_table())
        .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
        .and_then(|item| item.as_table())
        .is_some_and(|table| !table_matches_codex_unified_official_provider(table));
    if existing_custom_conflicts {
        log::warn!(
            "官方 Codex 配置已存在自定义 [model_providers.custom]，跳过统一会话路由注入以避免激活未知路由"
        );
        return Ok(config_text.to_string());
    }

    doc["model_provider"] = toml_edit::value(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);

    if doc.get("model_providers").is_none() {
        let mut parent = toml_edit::Table::new();
        parent.set_implicit(true);
        doc["model_providers"] = toml_edit::Item::Table(parent);
    }
    if let Some(providers) = doc["model_providers"].as_table_mut() {
        if !providers.contains_key(CC_SWITCH_CODEX_MODEL_PROVIDER_ID) {
            providers.insert(
                CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
                toml_edit::Item::Table(codex_unified_official_provider_table()),
            );
        }
    }
    Ok(doc.to_string())
}

/// `inject_codex_unified_session_bucket` 的反向操作：从配置文本里剥掉注入的
/// 统一会话路由，保证切换回填不会把它带进数据库的存储配置（关闭开关后
/// 切换即可完全还原）。仅当形态与注入产物完全一致时才剥离；第三方模板和
/// 用户自定义的 `custom` 条目（带 base_url 等差异字段）原样保留。
pub fn strip_codex_unified_session_bucket(config_text: &str) -> Result<String, AppError> {
    if !config_text.contains("model_provider") {
        return Ok(config_text.to_string());
    }
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;

    if doc.get("model_provider").and_then(|item| item.as_str())
        != Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
    {
        return Ok(config_text.to_string());
    }
    let matches_injected = doc
        .get("model_providers")
        .and_then(|item| item.as_table())
        .and_then(|providers| providers.get(CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
        .and_then(|item| item.as_table())
        .is_some_and(table_matches_codex_unified_official_provider);
    if !matches_injected {
        return Ok(config_text.to_string());
    }

    doc.as_table_mut().remove("model_provider");
    let providers_empty = doc["model_providers"]
        .as_table_mut()
        .map(|providers| {
            providers.remove(CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
            providers.is_empty()
        })
        .unwrap_or(false);
    if providers_empty {
        doc.as_table_mut().remove("model_providers");
    }
    Ok(doc.to_string())
}

/// 统一会话开关开启时，把官方供应商 `{ auth, config }` 设置对象中的
/// config 文本注入共享 custom 路由；开关关闭或非官方供应商时不做改动。
///
/// 普通 live 写入（`write_codex_live_for_provider`）与代理接管备份
/// （`update_live_backup_from_provider`）两条落盘路径共用：接管期间
/// live 归代理所有，注入必须进备份，接管释放恢复的 live 才带统一路由。
pub fn apply_codex_unified_session_bucket_to_settings(
    category: Option<&str>,
    settings: &mut Value,
) -> Result<(), AppError> {
    if category != Some("official") || !crate::settings::unify_codex_session_history() {
        return Ok(());
    }
    let config_text = settings
        .get("config")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let injected = inject_codex_unified_session_bucket(&config_text)?;
    if injected != config_text {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("config".to_string(), Value::String(injected));
        }
    }
    Ok(())
}

/// Backfill helper: strip the unified-session injection from a live
/// `{ auth, config }` settings object before it is stored back to the DB.
pub fn strip_codex_unified_session_bucket_from_settings(
    settings: &mut Value,
) -> Result<(), AppError> {
    let Some(config_text) = settings
        .get("config")
        .and_then(|value| value.as_str())
        .map(str::to_string)
    else {
        return Ok(());
    };
    let stripped = strip_codex_unified_session_bucket(&config_text)?;
    if stripped != config_text {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("config".to_string(), Value::String(stripped));
        }
    }
    Ok(())
}

/// Backfill helper: strip `[mcp_servers]` from a live `{ auth, config }`
/// settings object before it is stored back to the DB.
///
/// MCP 服务器的 SSOT 是 DB 的 mcp_servers 表，live `config.toml` 里的
/// `[mcp_servers]` 只是每次写 live 之后由 MCP 同步重新投影的产物。若回填时
/// 烙进供应商存储配置，已在应用里删除的服务器会随下次激活该供应商被写回
/// live，而逐条 reconcile 只认识 DB 现存条目、永远清不掉这种孤儿。
pub fn strip_codex_mcp_servers_from_settings(settings: &mut Value) -> Result<(), AppError> {
    let Some(config_text) = settings
        .get("config")
        .and_then(|value| value.as_str())
        .map(str::to_string)
    else {
        return Ok(());
    };
    if !config_text.contains("mcp") {
        return Ok(());
    }
    let mut doc = config_text
        .parse::<DocumentMut>()
        .map_err(|e| AppError::Message(format!("Invalid Codex config.toml: {e}")))?;
    let mut changed = doc.as_table_mut().remove("mcp_servers").is_some();
    // 历史错误格式 [mcp.servers] 一并清理（live 侧 MCP 同步也做同样迁移）
    if let Some(mcp_tbl) = doc.get_mut("mcp").and_then(|item| item.as_table_like_mut()) {
        if mcp_tbl.remove("servers").is_some() {
            changed = true;
        }
        if mcp_tbl.is_empty() {
            doc.as_table_mut().remove("mcp");
        }
    }
    if changed {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert("config".to_string(), Value::String(doc.to_string()));
        }
    }
    Ok(())
}

/// Route a Codex live write between full auth+config or config-only.
///
/// Official providers with usable login material own `auth.json`. Third-party
/// providers only touch `config.toml`, keeping their bearer token in the active
/// model provider table so the user's ChatGPT login cache survives switches.
///
/// 统一会话开关开启时，官方配置在落盘前注入共享的 `custom` 路由
/// （见 `inject_codex_unified_session_bucket`）。
pub fn write_codex_live_for_provider(
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
) -> Result<(), AppError> {
    write_codex_live_for_provider_with_context(
        category,
        auth,
        config_text,
        category == Some("official"),
    )
}

fn write_codex_live_for_provider_with_context(
    category: Option<&str>,
    auth: &Value,
    config_text: Option<&str>,
    is_official_context: bool,
) -> Result<(), AppError> {
    let unified_official_config = unified_official_codex_config(category, config_text)?;
    let config_text = unified_official_config.as_deref().or(config_text);

    let auth_to_write = codex_provider_live_auth_to_write(category, auth);
    reconcile_codex_live_with_auth_atomic(auth_to_write, |live| {
        let merged = config_text
            .map(|provider_config| {
                merge_codex_provider_config_for_context(live, provider_config, is_official_context)
            })
            .transpose()?
            .unwrap_or_else(|| live.to_string());
        if auth_to_write.is_some() {
            Ok(merged)
        } else {
            prepare_codex_provider_live_config(auth, &merged)
        }
    })
    .map(|_| ())
}

pub(crate) fn unified_official_codex_config(
    category: Option<&str>,
    config_text: Option<&str>,
) -> Result<Option<String>, AppError> {
    if category == Some("official") && crate::settings::unify_codex_session_history() {
        inject_codex_unified_session_bucket(config_text.unwrap_or("")).map(Some)
    } else {
        Ok(None)
    }
}

pub(crate) fn codex_provider_live_auth_to_write<'a>(
    category: Option<&str>,
    auth: &'a Value,
) -> Option<&'a Value> {
    (category == Some("official")
        && codex_auth_has_login_material(auth)
        && !should_preserve_live_codex_oauth_for_official_switch(auth))
    .then_some(auth)
}

pub(crate) fn prepare_codex_provider_catalog_candidate(
    live: &str,
    provider_config: &str,
    auth: &Value,
    write_auth: bool,
) -> Result<String, AppError> {
    let merged = merge_codex_provider_config_texts(live, provider_config)?;
    if write_auth {
        Ok(merged)
    } else {
        prepare_codex_provider_live_config(auth, &merged)
    }
}

/// Build the live Codex config for provider switching.
///
/// The stored provider keeps its API key in `auth.OPENAI_API_KEY`. Live Codex
/// requests can use a provider-scoped `experimental_bearer_token`, so switching
/// providers only needs to update `config.toml`; `auth.json` stays as the user's
/// long-lived ChatGPT login cache.
pub fn prepare_codex_provider_live_config(
    auth: &Value,
    config_text: &str,
) -> Result<String, AppError> {
    let token = extract_codex_auth_api_key(auth)
        .or_else(|| extract_codex_experimental_bearer_token(config_text));

    let migrated = migrate_stale_reserved_codex_provider_tables(config_text, token.is_some())?;
    let config_text = migrated.as_deref().unwrap_or(config_text);

    Ok(match token {
        Some(token) => set_codex_experimental_bearer_token(config_text, &token)?,
        None => config_text.to_string(),
    })
}

/// During DB backfill, lift a live `experimental_bearer_token` back into
/// `auth.OPENAI_API_KEY` so the stored provider keeps its canonical shape
/// and generated live tokens don't leak into stored provider TOML.
///
/// Only intervenes when the live config actually carries a bearer token —
/// otherwise the function is a no-op so the caller's normal backfill path
/// (which keeps live `auth` as the authoritative source) is unaffected.
pub fn restore_codex_provider_token_for_backfill(
    settings: &mut Value,
    template_settings: &Value,
) -> Result<(), AppError> {
    let Some(config_text) = settings
        .get("config")
        .and_then(|value| value.as_str())
        .map(str::to_string)
    else {
        return Ok(());
    };

    let Some(token) = extract_codex_experimental_bearer_token(&config_text) else {
        return Ok(());
    };

    let cleaned_config = remove_codex_experimental_bearer_token(&config_text)?;

    if let Some(obj) = settings.as_object_mut() {
        obj.insert("config".to_string(), Value::String(cleaned_config));

        let mut auth = template_settings
            .get("auth")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        if let Some(auth_obj) = auth.as_object_mut() {
            auth_obj.insert("OPENAI_API_KEY".to_string(), Value::String(token));
        }
        obj.insert("auth".to_string(), auth);
    }

    Ok(())
}

pub fn restore_codex_settings_for_backfill(
    settings: &mut Value,
    template_settings: &Value,
    restore_provider_token: bool,
) -> Result<(), AppError> {
    if restore_provider_token {
        restore_codex_provider_token_for_backfill(settings, template_settings)?;
    }

    // Keep the saved legacy profiles and selector together. Native config
    // preserves its own profiles across switches, so they cannot reconstruct
    // a provider's saved profile overrides.
    if let Some((text, saved)) = settings
        .get_mut("config")
        .zip(template_settings.get("config").and_then(Value::as_str))
    {
        if let Some(observed) = text.as_str() {
            if let Some(restored) = restore_saved_codex_config_fields(
                observed,
                saved,
                &[
                    &[RETIRED_CODEX_RESPONSE_STORAGE_KEY],
                    &["profile", "profiles"],
                ],
            )? {
                *text = Value::String(restored);
            }
        }
    }
    Ok(())
}

/// Update a field in Codex config.toml using toml_edit (syntax-preserving).
///
/// Supported fields:
/// - `"base_url"`: writes to `[model_providers.<current>].base_url` if `model_provider` exists,
///   otherwise falls back to top-level `base_url`.
/// - `"wire_api"`: writes to `[model_providers.<current>].wire_api` if `model_provider` exists,
///   otherwise falls back to top-level `wire_api`.
/// - `"model"` / `"model_catalog_json"`: writes to top-level field.
///
/// Empty value removes the field.
pub fn update_codex_toml_field(toml_str: &str, field: &str, value: &str) -> Result<String, String> {
    let mut doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|e| format!("TOML parse error: {e}"))?;

    let trimmed = value.trim();

    match field {
        "base_url" | "wire_api" => {
            let model_provider = doc
                .get("model_provider")
                .and_then(|item| item.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);

            if model_provider.as_deref() == Some(CODEX_OPENAI_MODEL_PROVIDER_ID) {
                if field == "base_url" {
                    if trimmed.is_empty() {
                        doc.as_table_mut().remove("openai_base_url");
                    } else {
                        doc["openai_base_url"] = toml_edit::value(trimmed);
                    }
                }
                return Ok(doc.to_string());
            }

            let is_native_gcp = model_provider.as_deref() == Some(CODEX_GCP_MODEL_PROVIDER_ID);
            if is_native_gcp && field == "wire_api" {
                return Ok(toml_str.to_string());
            }

            if let Some(provider_key) = model_provider {
                // Ensure [model_providers] table exists
                //
                // 用 as_table_like_mut 而非 as_table_mut：用户把配置写成 inline table
                // （`model_providers = { foo = {...} }`，TOML 合法）时 as_table_mut
                // 返回 None，会一路掉进下面的顶层 fallback——用户改的 base_url 被写到
                // 了错误层级且毫无提示。
                if doc
                    .get("model_providers")
                    .is_none_or(|item| item.as_table_like().is_none())
                {
                    // 键存在但不是表（`model_providers = 42`）时，下面这行会把用户
                    // 手写的值替换掉。旧代码在这种形状下会掉进顶层 fallback 而不动
                    // 它，所以归一化必须留痕——与 mcp/codex.rs、mcp/grokbuild.rs、
                    // opencode_config.rs 的同款处理保持一致。
                    if doc
                        .get("model_providers")
                        .is_some_and(|item| !item.is_none())
                    {
                        log::warn!("config.toml 的 model_providers 不是表，已重置为空表");
                    }
                    doc["model_providers"] = toml_edit::table();
                }

                if let Some(model_providers) = doc
                    .get_mut("model_providers")
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    // Ensure [model_providers.<provider_key>] table exists
                    if !model_providers.contains_key(&provider_key) {
                        model_providers.insert(&provider_key, toml_edit::table());
                    }

                    if let Some(provider_table) = model_providers
                        .get_mut(&provider_key)
                        .and_then(toml_edit::Item::as_table_like_mut)
                    {
                        if !is_native_gcp
                            && provider_table
                                .get("name")
                                .and_then(|item| item.as_str())
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                                .is_none()
                        {
                            provider_table.insert("name", toml_edit::value(provider_key.as_str()));
                        }
                        if trimmed.is_empty() {
                            provider_table.remove(field);
                        } else {
                            provider_table.insert(field, toml_edit::value(trimmed));
                        }
                        return Ok(doc.to_string());
                    }
                }

                if is_native_gcp {
                    return Err("model_providers.gcp must be a table".to_string());
                }
                log::warn!(
                    "config.toml 的 [model_providers.{provider_key}] 结构异常，{field} 改写为顶层字段"
                );
            }

            // Fallback: no model_provider or structure mismatch → top-level field
            if trimmed.is_empty() {
                doc.as_table_mut().remove(field);
            } else {
                doc[field] = toml_edit::value(trimmed);
            }
        }
        "model" | "model_catalog_json" => {
            if trimmed.is_empty() {
                doc.as_table_mut().remove(field);
            } else {
                doc[field] = toml_edit::value(trimmed);
            }
        }
        _ => return Err(format!("unsupported field: {field}")),
    }

    Ok(doc.to_string())
}

/// Remove `base_url` from the active model_provider section only if it matches `predicate`.
/// Also removes top-level `base_url` if it matches.
/// Used by proxy cleanup to strip local proxy URLs without touching user-configured URLs.
pub fn remove_codex_toml_base_url_if(toml_str: &str, predicate: impl Fn(&str) -> bool) -> String {
    let mut doc = match toml_str.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(_) => return toml_str.to_string(),
    };

    let model_provider = doc
        .get("model_provider")
        .and_then(|item| item.as_str())
        .map(str::to_string);

    if let Some(provider_key) = model_provider {
        if let Some(model_providers) = doc
            .get_mut("model_providers")
            .and_then(|v| v.as_table_mut())
        {
            if let Some(provider_table) = model_providers
                .get_mut(provider_key.as_str())
                .and_then(|v| v.as_table_mut())
            {
                let should_remove = provider_table
                    .get("base_url")
                    .and_then(|item| item.as_str())
                    .map(&predicate)
                    .unwrap_or(false);
                if should_remove {
                    provider_table.remove("base_url");
                }
            }
        }
    }

    // Fallback: also clean up top-level base_url if it matches
    let should_remove_root = doc
        .get("base_url")
        .and_then(|item| item.as_str())
        .map(&predicate)
        .unwrap_or(false);
    if should_remove_root {
        doc.as_table_mut().remove("base_url");
    }

    let should_remove_openai = doc
        .get("openai_base_url")
        .and_then(|item| item.as_str())
        .map(&predicate)
        .unwrap_or(false);
    if should_remove_openai {
        doc.as_table_mut().remove("openai_base_url");
    }

    doc.to_string()
}

#[cfg(test)]
mod tests {
    include!("codex_config_tests_body.rs");
}
