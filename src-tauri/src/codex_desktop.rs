use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Output};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use std::time::Instant;

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::codex_config::{
    codex_model_catalog_matches_live_snapshot, codex_model_catalog_revision_from_config,
};
use crate::codex_multirouter::catalog::{CatalogModelIndex, CatalogModelLookup};
use crate::proxy::codex_turn_recovery::{
    proxy_recovery_request_model, valid_continuation_identifier, ObservedUsageLimitTurn,
    ProxyUsageLimitTurn, UnreadyUsageLimitTurn,
};

#[cfg(any(target_os = "windows", test))]
#[path = "codex_windows_launch.rs"]
mod windows_launch;

#[path = "codex_owner_remote.rs"]
pub(crate) mod owner_remote;

pub(crate) const DEFAULT_CODEX_DEBUG_PORT: u16 = 9229;
pub(crate) const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(2);
const CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const CODEX_CONTINUATION_PREPARATION_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const CODEX_CONTINUATION_ACK_TIMEOUT: Duration = Duration::from_secs(20);
// Native process/listener probes share the configured monitor's eight-second budget.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
pub(crate) const CODEX_NATIVE_QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const MODEL_PICKER_PATCH_KEY: &str = "__ccSwitchCodexAppCompatibilityV9";
const REMEMBERED_CODEX_DESKTOP_EXECUTABLE_FILENAME: &str = "codex-desktop-executable.json";
pub(crate) const MANUAL_SUMMARY_REQUEST_MARKER: &str =
    "[CCSwitch internal request: manual-summary-v1]";
pub(crate) const MANUAL_SUMMARY_REQUEST_INSTRUCTION: &str =
    "This is a manual coding-agent summary, not context compaction.";
static CODEX_REQUEST_HEALTH_WARNINGS: OnceLock<Mutex<HashMap<String, CodexRequestHealthWarning>>> =
    OnceLock::new();
static CODEX_REQUEST_HEALTH_WARNING_SYNC: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static CODEX_REQUEST_HEALTH_WARNINGS_SUPPRESSED: AtomicBool = AtomicBool::new(false);
static CODEX_RENDERER_RUNTIME_FINGERPRINT: OnceLock<String> = OnceLock::new();
#[cfg(any(target_os = "macos", test))]
const CODEX_DESKTOP_BUNDLE_IDENTIFIER: &str = "com.openai.codex";

fn codex_renderer_runtime_fingerprint() -> &'static str {
    CODEX_RENDERER_RUNTIME_FINGERPRINT
        .get_or_init(|| {
            let mut hasher = Sha256::new();
            hasher.update(b"ccswitch-codex-renderer-runtime-fingerprint-v2\0");
            hasher.update(codex_renderer_runtime_template_for_fingerprint().as_bytes());
            let digest = hasher.finalize();
            let encoded = digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            format!("sha256-{encoded}")
        })
        .as_str()
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexRequestHealthWarning {
    pub token: String,
    pub title: String,
    pub detail: String,
    pub instruction: String,
    pub expires_at_ms: u64,
}

fn codex_request_health_warnings() -> &'static Mutex<HashMap<String, CodexRequestHealthWarning>> {
    CODEX_REQUEST_HEALTH_WARNINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn codex_request_health_warning_sync_lock() -> &'static tokio::sync::Mutex<()> {
    CODEX_REQUEST_HEALTH_WARNING_SYNC.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(target_os = "windows")]
pub(crate) fn show_codex_request_health_warning(warning: CodexRequestHealthWarning) {
    let settings = crate::settings::get_settings();
    if !crate::settings::request_health_windows_notifications_active(&settings.request_health) {
        clear_codex_request_health_warnings();
        return;
    }
    CODEX_REQUEST_HEALTH_WARNINGS_SUPPRESSED.store(false, Ordering::Release);
    codex_request_health_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(warning.token.clone(), warning);
    spawn_codex_request_health_warning_sync();
}

pub(crate) fn clear_codex_request_health_warnings() {
    CODEX_REQUEST_HEALTH_WARNINGS_SUPPRESSED.store(true, Ordering::Release);
    codex_request_health_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    spawn_codex_request_health_warning_sync();
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn hide_codex_request_health_warning(token: &str) {
    if codex_request_health_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(token)
        .is_some()
    {
        spawn_codex_request_health_warning_sync();
    }
}

fn spawn_codex_request_health_warning_sync() {
    schedule_codex_request_health_warning_sync(|| {
        tauri::async_runtime::spawn(async {
            if let Err(error) = sync_codex_request_health_warnings().await {
                log::debug!("[RequestHealth] Codex advisory warning was not injected: {error}");
            }
        });
    });
}

fn schedule_codex_request_health_warning_sync(spawn_sync: impl FnOnce()) {
    if crate::config::automatic_codex_desktop_effects_allowed() {
        spawn_sync();
    }
}

async fn sync_codex_request_health_warnings() -> Result<usize, String> {
    let _sync_guard = codex_request_health_warning_sync_lock().lock().await;
    let settings = crate::settings::get_settings();
    let suppressed = CODEX_REQUEST_HEALTH_WARNINGS_SUPPRESSED.load(Ordering::Acquire)
        || !crate::settings::request_health_windows_notifications_active(&settings.request_health);
    let mut warnings = codex_request_health_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .cloned()
        .collect::<Vec<_>>();
    if suppressed {
        warnings.clear();
    }
    warnings.sort_by(|left, right| left.token.cmp(&right.token));
    let warnings_json = serde_json::to_string(&warnings)
        .map_err(|error| format!("Failed to serialize Codex Request Health warnings: {error}"))?;
    let script = format!(
        r#"(() => {{
          const state = window[{patch_key:?}];
          if (!state || typeof state.syncRequestHealthWarnings !== "function") return false;
          state.syncRequestHealthWarnings({warnings_json}, {suppressed});
          return true;
        }})()"#,
        patch_key = MODEL_PICKER_PATCH_KEY,
    );
    let mut updated_targets = 0usize;
    for (_, targets) in discover_codex_page_targets().await.pages_by_port {
        for target in targets {
            let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
                continue;
            };
            let evaluation = evaluate_cdp_expression(websocket_url, &script).await?;
            if evaluation
                .pointer("/result/result/value")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                updated_targets += 1;
            }
        }
    }
    Ok(updated_targets)
}
/// Codex App 历史目录与模型兼容层安装命令的执行结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexModelPickerUnlockResult {
    pub attempted_ports: Vec<u16>,
    pub debug_port: Option<u16>,
    pub target_id: Option<String>,
    pub target_title: Option<String>,
    pub target_url: Option<String>,
    pub model_count: usize,
    pub model_names: Vec<String>,
    pub injected: bool,
    pub launched: bool,
    pub codex_executable: Option<String>,
    pub history_sync_requested: bool,
    pub history_catalog_complete: Option<bool>,
    pub history_catalog_count: Option<usize>,
    pub all_provider_history_patched: bool,
    pub history_refresh_requested: bool,
    pub message: String,
}

/// renderer 脚本返回的新版历史目录同步证据。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CodexAppCompatibilityEvidence {
    model_count: usize,
    catalog_diagnostics: Option<CodexModelCatalogDiagnostics>,
    picker_diagnostics: Option<CodexModelPickerDiagnostics>,
    reasoning_query_cache_count: Option<usize>,
    catalog_payload_preserved: bool,
    app_server_patch_installed: bool,
    history_sync_requested: bool,
    history_catalog_complete: Option<bool>,
    history_catalog_count: Option<usize>,
    all_provider_history_patched: bool,
    history_refresh_requested: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexModelCatalogDiagnostics {
    reasoning_model_count: usize,
    max_effort_model_count: usize,
    ultra_effort_model_count: usize,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CodexModelPickerReadiness {
    Ready,
    #[default]
    Pending,
    Error,
    Mismatch,
    Unverified,
    NotRequired,
}

/// Unlocked options read from a mounted composer for a model in the managed catalog.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CodexComposerEffortOptions {
    pub(crate) model: String,
    pub(crate) efforts: Vec<String>,
    pub(crate) catalog_declares_max: bool,
}

/// Fresh renderer observation. Installation currentness remains independent of
/// picker readiness so a pending query never cancels asynchronous discovery.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexRendererCompatibilityObservation {
    pub(crate) current: bool,
    pub(crate) picker_status: CodexModelPickerReadiness,
    pub(crate) app_server_ready: bool,
    #[serde(default)]
    pub(crate) picker_diagnostics: Option<CodexModelPickerDiagnosticsCounts>,
    #[serde(default)]
    pub(crate) composer_effort_options: Option<CodexComposerEffortOptions>,
    #[serde(default)]
    pub(crate) picker_verification_issues: Vec<String>,
}

impl Default for CodexRendererCompatibilityObservation {
    fn default() -> Self {
        Self {
            current: false,
            picker_status: CodexModelPickerReadiness::Unverified,
            app_server_ready: false,
            picker_diagnostics: None,
            composer_effort_options: None,
            picker_verification_issues: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub(crate) struct CodexModelPickerDiagnostics {
    status: CodexModelPickerReadiness,
    picker_observer_count: usize,
    success_observer_count: usize,
    error_observer_count: usize,
    pending_observer_count: usize,
    unsupported_observer_count: usize,
    unreadable_observer_count: usize,
    native_visibility_unverified_observer_count: usize,
    boolean_control_unverified_model_count: usize,
    boolean_control_ready_model_count: usize,
    boolean_control_not_observed_model_count: usize,
    effort_mismatch_count: usize,
    flag_mismatch_count: usize,
    missing_max_model_count: usize,
    missing_ultra_model_count: usize,
    selected_max_model_count: usize,
    selected_ultra_model_count: usize,
}

/// Counts-only picker telemetry exposed to the guardian/status page.
///
/// Keep this separate from `CodexModelPickerDiagnostics`: the latter also
/// carries the internal readiness status, while the guardian owns the
/// aggregate status for all current renderer targets.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CodexModelPickerDiagnosticsCounts {
    pub(crate) picker_observer_count: usize,
    pub(crate) success_observer_count: usize,
    pub(crate) error_observer_count: usize,
    pub(crate) pending_observer_count: usize,
    pub(crate) unsupported_observer_count: usize,
    pub(crate) unreadable_observer_count: usize,
    pub(crate) native_visibility_unverified_observer_count: usize,
    #[serde(default)]
    pub(crate) boolean_control_unverified_model_count: usize,
    #[serde(default)]
    pub(crate) boolean_control_ready_model_count: usize,
    #[serde(default)]
    pub(crate) boolean_control_not_observed_model_count: usize,
    pub(crate) effort_mismatch_count: usize,
    pub(crate) flag_mismatch_count: usize,
    pub(crate) missing_max_model_count: usize,
    pub(crate) missing_ultra_model_count: usize,
    pub(crate) selected_max_model_count: usize,
    pub(crate) selected_ultra_model_count: usize,
}

impl CodexModelPickerDiagnostics {
    fn counts(&self) -> CodexModelPickerDiagnosticsCounts {
        CodexModelPickerDiagnosticsCounts {
            picker_observer_count: self.picker_observer_count,
            success_observer_count: self.success_observer_count,
            error_observer_count: self.error_observer_count,
            pending_observer_count: self.pending_observer_count,
            unsupported_observer_count: self.unsupported_observer_count,
            unreadable_observer_count: self.unreadable_observer_count,
            native_visibility_unverified_observer_count: self
                .native_visibility_unverified_observer_count,
            boolean_control_unverified_model_count: self.boolean_control_unverified_model_count,
            boolean_control_ready_model_count: self.boolean_control_ready_model_count,
            boolean_control_not_observed_model_count: self.boolean_control_not_observed_model_count,
            effort_mismatch_count: self.effort_mismatch_count,
            flag_mismatch_count: self.flag_mismatch_count,
            missing_max_model_count: self.missing_max_model_count,
            missing_ultra_model_count: self.missing_ultra_model_count,
            selected_max_model_count: self.selected_max_model_count,
            selected_ultra_model_count: self.selected_ultra_model_count,
        }
    }
}

/// 注入脚本需要的模型目录投影，避免把整个 catalog 私有字段泄漏到 renderer。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexModelCatalogProjection {
    default_model: Option<String>,
    model_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog_revision: Option<String>,
    catalog_available: bool,
    model_names: Vec<String>,
    models: Vec<Value>,
}

pub(crate) enum CodexModelCatalogLoadOutcome {
    Managed(CodexModelCatalogProjection),
    Unmanaged { model_provider: Option<String> },
}

impl CodexModelCatalogProjection {
    /// 构造不含路由模型的兼容投影，使历史目录修复不依赖 CCSM 模型目录是否已生成。
    pub(crate) fn empty() -> Self {
        Self {
            default_model: None,
            model_provider: None,
            catalog_revision: None,
            catalog_available: false,
            model_names: Vec::new(),
            models: Vec::new(),
        }
    }

    /// 返回本次 renderer 注入实际使用的目录指纹。
    pub(crate) fn fingerprint(&self) -> String {
        let payload = serde_json::to_vec(self).unwrap_or_default();
        hex::encode(Sha256::digest(payload))
    }
}

/// Chrome DevTools Protocol `/json` 返回的页面 target 摘要。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct CdpTarget {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) target_type: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub(crate) web_socket_debugger_url: Option<String>,
    // Local transport provenance, never authority supplied by `/json`.
    #[serde(skip)]
    pub(crate) source_endpoint: Option<IpAddr>,
}

// A failed managed snapshot must leave the renderer untouched. Only a proven
// unmanaged config may install an empty payload to release picker ownership.
fn resolve_codex_model_picker_catalog(
    outcome: Result<CodexModelCatalogLoadOutcome, String>,
) -> Result<(CodexModelCatalogProjection, bool), String> {
    Ok(match outcome? {
        CodexModelCatalogLoadOutcome::Managed(catalog) => (catalog, false),
        CodexModelCatalogLoadOutcome::Unmanaged { model_provider } => {
            let mut projection = CodexModelCatalogProjection::empty();
            projection.model_provider = model_provider;
            (projection, true)
        }
    })
}

/// 尝试为当前或新启动的 Codex App 安装 renderer 兼容层。
///
/// 副作用：
/// - 若发现已开放 CDP 的 Codex renderer，会触发新版历史目录同步并修复模型菜单；
/// - 若未发现 CDP 且 Codex 未运行，会以 remote debugging 参数启动 Codex。
pub async fn unlock_codex_model_picker() -> Result<CodexModelPickerUnlockResult, String> {
    unlock_codex_model_picker_with_launch_port(DEFAULT_CODEX_DEBUG_PORT).await
}

pub(crate) async fn unlock_codex_model_picker_with_launch_port(
    launch_port: u16,
) -> Result<CodexModelPickerUnlockResult, String> {
    let (catalog, catalog_released) =
        resolve_codex_model_picker_catalog(load_cc_switch_model_catalog_projection_outcome())?;
    let discovery = discover_codex_page_targets().await;

    if let Some(result) =
        try_inject_on_discovered_targets(&catalog, &discovery, catalog_released, None).await
    {
        return Ok(result);
    }

    if let Some(running_main) = detect_running_codex_desktop().await? {
        let remembered = remember_codex_desktop_executable(&running_main).ok();
        return Ok(CodexModelPickerUnlockResult {
            debug_port: discovery.page_port().or(discovery.pending_port),
            message: codex_renderer_injection_failure_message(&discovery).to_string(),
            attempted_ports: discovery.attempted_ports,
            target_id: None,
            target_title: None,
            target_url: None,
            model_count: catalog.model_names.len(),
            model_names: catalog.model_names,
            injected: false,
            launched: false,
            codex_executable: Some(
                remembered
                    .as_ref()
                    .unwrap_or(&running_main)
                    .display()
                    .to_string(),
            ),
            history_sync_requested: false,
            history_catalog_complete: None,
            history_catalog_count: None,
            all_provider_history_patched: false,
            history_refresh_requested: false,
        });
    }
    if !discovery.complete || discovery.page_port().is_some() {
        return Err("Codex Desktop changed or its connection could not be verified. Check again before launching Codex.".to_string());
    }

    let executable =
        resolve_codex_executable().ok_or_else(codex_desktop_executable_not_found_message)?;
    launch_codex_with_debug_port(&executable, launch_port)?;

    for _ in 0..30 {
        let discovery = discover_codex_page_targets_at_ports(Some(&[launch_port])).await;
        if let Some(result) =
            try_inject_on_discovered_targets(&catalog, &discovery, catalog_released, None).await
        {
            return Ok(CodexModelPickerUnlockResult {
                launched: true,
                codex_executable: Some(executable.display().to_string()),
                ..result
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    Ok(CodexModelPickerUnlockResult {
        attempted_ports: vec![launch_port],
        debug_port: Some(launch_port),
        target_id: None,
        target_title: None,
        target_url: None,
        model_count: catalog.model_names.len(),
        model_names: catalog.model_names,
        injected: false,
        launched: true,
        codex_executable: Some(executable.display().to_string()),
        history_sync_requested: false,
        history_catalog_complete: None,
        history_catalog_count: None,
        all_provider_history_patched: false,
        history_refresh_requested: false,
        message: "Codex launched with remote debugging. The renderer connection is still pending. Check again to retry.".to_string(),
    })
}

pub(crate) async fn verified_codex_desktop_debug_port() -> Option<u16> {
    discover_codex_page_targets().await.page_port()
}

fn codex_renderer_injection_failure_message(discovery: &CodexCdpDiscovery) -> &'static str {
    if discovery.page_port().is_some() {
        "Codex renderer target detected on a CDP port. The compatibility layer is still pending. Retry the renderer compatibility check."
    } else if discovery.pending_port.is_some() {
        "Codex Desktop's debugging listener is available. The renderer is still connecting. Check again to retry."
    } else if !discovery.complete {
        "CCSwitchMulti could not verify the Codex Desktop debugging connection. Check again to retry."
    } else {
        "Codex Desktop is already running without an injectable CDP port. Fully quit Codex Desktop, then launch it from CCSwitchMulti to enable the connection."
    }
}

/// 在用户显式开启的“随 CCSwitchMulti 启动 Codex Desktop”设置下启动 Codex。
///
/// 这个入口不属于系统自启注册流程；调用方必须先读取独立设置。已有 Codex
/// 主进程时保持幂等，不重复拉起或干扰现有会话。
pub(crate) fn launch_codex_desktop_with_ccswitch(enabled: bool) -> Result<bool, String> {
    if !enabled {
        return Ok(false);
    }
    let codex_running = checked_running_codex_desktop()?.is_some();
    if !should_launch_codex_desktop_with_ccswitch(enabled, codex_running) {
        return Ok(false);
    }

    let executable =
        resolve_codex_executable().ok_or_else(codex_desktop_executable_not_found_message)?;
    launch_codex_with_debug_port(&executable, DEFAULT_CODEX_DEBUG_PORT)?;
    Ok(true)
}

pub(crate) fn is_codex_desktop_running() -> bool {
    detect_running_codex_main_process().is_some()
}

fn should_launch_codex_desktop_with_ccswitch(enabled: bool, codex_running: bool) -> bool {
    enabled && !codex_running
}

/// 返回当前平台的 Desktop 可执行文件发现失败说明，避免 Windows-only 文案误导 macOS/Linux 用户。
fn codex_desktop_executable_not_found_message() -> String {
    let platform_sources = if cfg!(target_os = "windows") {
        "running Desktop process, remembered Desktop path, MSIX/Appx package metadata and manifest, App Paths registry entries, PATH commands, and common local install folders"
    } else if cfg!(target_os = "macos") {
        "running Desktop process, remembered Desktop path, /Applications, ~/Applications, and Spotlight-discovered com.openai.codex bundles (Codex.app or ChatGPT.app)"
    } else if cfg!(target_os = "linux") {
        "running Desktop process, remembered Desktop path, PATH entries for Codex/Codex.AppImage, .desktop entries with absolute Exec paths, and common AppImage or /opt install folders"
    } else {
        "running Desktop process, remembered Desktop path, and platform-specific install folders"
    };
    format!(
        "Codex Desktop executable was not found. CCSwitchMulti checked {platform_sources}. Install or start the Codex Desktop app once. The Desktop menu unlock flow will not launch CLI/app-server codex as an Electron shell; Codex CLI/app-server is still supported through live config.toml, model_catalog_json, the local /v1/models endpoint, and MultiRouter request routing."
    )
}

/// 从 cc-switch 生成的 catalog 中读取模型名和 renderer 需要的最小描述。
fn parse_codex_live_config_snapshot(text: &str) -> Result<toml::Value, String> {
    text.parse::<toml::Value>()
        .map_err(|_| "The active Codex config is malformed".to_string())
}

fn codex_catalog_path_from_live_snapshot(
    config: &toml::Value,
    config_text: &str,
    config_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let empty_catalog_marker =
        crate::codex_config::codex_empty_catalog_marker_is_valid(config_text);
    let Some(pointer) = config.get("model_catalog_json") else {
        // Codex 0.173+ rejects a native catalog containing `models = []`.
        // CCSwitch therefore omits its managed pointer for a canonical empty
        // catalog and carries only this standalone revision marker. Resolve
        // that marker to the managed file so the Desktop renderer sees the
        // authoritative empty catalog instead of stale cache/inline rows.
        if empty_catalog_marker {
            return Ok(Some(config_dir.join(
                crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME,
            )));
        }
        return Ok(None);
    };
    let pointer = pointer
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "The active Codex catalog pointer is malformed".to_string())?;
    // A canonical empty catalog intentionally omits CCSwitch's native pointer
    // on current Codex runtimes. When a user-owned pointer is present alongside
    // the standalone marker, preserve that pointer in config.toml but keep the
    // CCSwitch canonical empty catalog authoritative for the renderer. A
    // CCSwitch-owned pointer still follows the normal containment/revision
    // resolution path below.
    let pointer_is_cc_switch_owned = Path::new(pointer)
        .file_name()
        .and_then(|name| name.to_str())
        == Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
    if empty_catalog_marker && !pointer_is_cc_switch_owned {
        return Ok(Some(config_dir.join(
            crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME,
        )));
    }
    let resolved = crate::codex_config::resolve_cc_switch_catalog_path(config_text, config_dir);
    if resolved.is_none()
        && Path::new(pointer)
            .file_name()
            .and_then(|name| name.to_str())
            == Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
    {
        return Err("The active CCSwitchMulti catalog pointer is invalid".to_string());
    }
    Ok(resolved)
}

pub(crate) fn load_cc_switch_model_catalog_projection_outcome(
) -> Result<CodexModelCatalogLoadOutcome, String> {
    let config_text =
        crate::codex_config::read_existing_codex_config_text().map_err(|e| e.to_string())?;
    let config = parse_codex_live_config_snapshot(&config_text)?;
    let config_dir = crate::codex_config::get_codex_config_dir();
    let default_model = config
        .get("model")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let model_provider = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .or_else(|| Some("openai".to_string()));
    let catalog_path = codex_catalog_path_from_live_snapshot(&config, &config_text, &config_dir)?;
    let Some(catalog_path) = catalog_path else {
        if crate::codex_config::read_existing_codex_config_text().map_err(|e| e.to_string())?
            != config_text
        {
            return Err("The active Codex config changed while reading its catalog".to_string());
        }
        return Ok(CodexModelCatalogLoadOutcome::Unmanaged { model_provider });
    };
    let catalog_revision = codex_model_catalog_revision_from_config(&config_text);
    let catalog = crate::codex_config::read_codex_model_catalog_text(&catalog_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let cache_path = config_dir.join("models_cache.json");
    let cache = crate::config::read_json_file::<Value>(&cache_path).ok();
    let inline_catalog = read_active_codex_provider_inline_model_catalog(&config);
    // A provider switch must not bind files read from one config revision to
    // the provider from another revision. Keep the last renderer payload until
    // the writer has finished publishing a consistent snapshot.
    if crate::codex_config::read_existing_codex_config_text().map_err(|e| e.to_string())?
        != config_text
    {
        return Err("The active Codex config changed while reading its catalog".to_string());
    }
    select_cc_switch_model_catalog_projection(
        catalog.as_ref(),
        cache.as_ref(),
        inline_catalog.as_ref(),
        default_model,
        model_provider,
        catalog_revision.as_deref(),
    )
    .map(CodexModelCatalogLoadOutcome::Managed)
    .ok_or_else(|| {
        format!(
            "No routed models were found in {}, the CCSwitchMulti models cache, or the active provider inline catalog",
            catalog_path.display()
        )
    })
}

fn select_cc_switch_model_catalog_projection(
    catalog: Option<&Value>,
    cache: Option<&Value>,
    inline_catalog: Option<&Value>,
    default_model: Option<String>,
    model_provider: Option<String>,
    catalog_revision: Option<&str>,
) -> Option<CodexModelCatalogProjection> {
    // The canonical modelCatalog is authoritative even when it is empty. Do
    // not reinterpret a top-level array as the canonical schema: accepting it
    // here can turn a malformed/legacy value into an empty managed catalog.
    if let Some(catalog) = catalog.filter(|catalog| {
        codex_model_catalog_matches_live_snapshot(
            catalog,
            model_provider.as_deref(),
            catalog_revision,
            true,
        )
    }) {
        if let Some(projection) = codex_model_catalog_projection_from_value_with_shape(
            catalog,
            default_model.clone(),
            model_provider.clone(),
            catalog_revision,
            false,
        ) {
            return Some(projection);
        }
    }

    // Fallback sources are best-effort snapshots. An empty fallback must not
    // prevent a later source (notably the active provider's inline catalog)
    // from supplying usable models. If every fallback is empty, report a load
    // failure and retain the existing renderer state until a usable snapshot
    // is published. Only a canonical empty catalog can clear the picker.
    let cache = cache.filter(|cache| {
        cache.get("etag").and_then(Value::as_str) == Some("cc-switch-model-catalog")
            && codex_model_catalog_matches_live_snapshot(
                cache,
                model_provider.as_deref(),
                catalog_revision,
                false,
            )
    });
    // For legacy snapshots the inline rows have stronger ownership evidence:
    // they came from the same TOML snapshot as the active provider.
    let fallback_candidates = if catalog_revision.is_some() {
        [cache, inline_catalog]
    } else {
        [inline_catalog, cache]
    };
    for candidate in fallback_candidates.into_iter().flatten() {
        let Some(projection) = codex_model_catalog_projection_from_value_with_shape(
            candidate,
            default_model.clone(),
            model_provider.clone(),
            catalog_revision,
            true,
        ) else {
            continue;
        };
        if !projection.model_names.is_empty() {
            return Some(projection);
        }
    }
    None
}

/// 从单个目录值构造 renderer 投影。
///
/// `models: []` 是一个结构上完整且权威的目录，不能继续回退到陈旧缓存；
/// 只有缺少数组或形状损坏的值才返回 `None`，让调用方尝试下一个来源。
#[cfg(test)]
fn codex_model_catalog_projection_from_value(
    catalog: &Value,
    default_model: Option<String>,
    model_provider: Option<String>,
) -> Option<CodexModelCatalogProjection> {
    codex_model_catalog_projection_from_value_with_shape(
        catalog,
        default_model,
        model_provider,
        None,
        false,
    )
}

fn codex_model_catalog_projection_from_value_with_shape(
    catalog: &Value,
    default_model: Option<String>,
    model_provider: Option<String>,
    catalog_revision: Option<&str>,
    allow_top_level_array: bool,
) -> Option<CodexModelCatalogProjection> {
    let has_structural_models_array = catalog.get("models").is_some_and(Value::is_array)
        || (allow_top_level_array && catalog.is_array());
    if !has_structural_models_array {
        return None;
    }
    let (model_names, models) = codex_model_entries_from_catalog_value(catalog);
    Some(CodexModelCatalogProjection {
        default_model: default_model.or_else(|| model_names.first().cloned()),
        model_provider,
        catalog_revision: catalog_revision.map(str::to_string),
        catalog_available: true,
        model_names,
        models,
    })
}

/// Select the payload to expose to the renderer across repeated compatibility
/// injections. A transiently unavailable source may reuse the last complete
/// catalog for the same provider, but it must never cross a provider boundary.
fn catalog_payload_selection_core_script() -> &'static str {
    include_str!("resources/codex_desktop/catalog_payload_selection.js")
}

fn app_server_model_list_scope_core_script() -> &'static str {
    include_str!("resources/codex_desktop/app_server_model_list_scope.js")
}

/// 从当前活动 provider 的 TOML 内联 `models` 读取最后一道模型菜单回退。
///
/// 生成 live config 时，CCSM 会把同一份路由目录同时投射到 JSON catalog、models cache
/// 和活动 provider 内联数组。任一 JSON 文件短暂不可读时，内联数组仍能避免整次 Desktop
/// 会话安装空白名单；这里仅读取活动 provider，不能把未启用 provider 的模型重新注入。
fn read_active_codex_provider_inline_model_catalog(parsed: &toml::Value) -> Option<Value> {
    let provider_id = parsed.get("model_provider").and_then(toml::Value::as_str)?;
    let models = parsed
        .get("model_providers")
        .and_then(|providers| providers.get(provider_id))
        .and_then(|provider| provider.get("models"))
        .and_then(toml::Value::as_array)?
        .clone();
    serde_json::to_value(models)
        .ok()
        .map(|models| json!({ "models": models }))
}

/// 提取 catalog 内所有 Codex Desktop 可识别的模型条目。
fn codex_model_entries_from_catalog_value(catalog: &Value) -> (Vec<String>, Vec<Value>) {
    let Some(entries) = catalog
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| catalog.as_array())
    else {
        return (Vec::new(), Vec::new());
    };

    // Resolve against the full inventory. An excluded row can still make an
    // identity ambiguous or outrank another row's legacy slug/name.
    let catalog = CatalogModelIndex::from_rows(entries);
    let mut names = Vec::new();
    let mut projected = Vec::new();

    for entry in entries {
        if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(model_name) = codex_model_name(entry) else {
            continue;
        };
        if !matches!(
            catalog.lookup(&model_name),
            CatalogModelLookup::Found(owner) if std::ptr::eq(owner, entry)
        ) {
            continue;
        }
        names.push(model_name.clone());
        projected.push(project_codex_model_descriptor(entry, &model_name));
    }

    (names, projected)
}

/// 从单个 catalog 条目中提取稳定模型名，兼容官方/旧版字段别名。
fn codex_model_name(entry: &Value) -> Option<String> {
    ["model", "id", "slug", "name"].into_iter().find_map(|key| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    })
}

/// 将 catalog 条目补齐成 renderer 可直接消费的模型描述。
fn project_codex_model_descriptor(entry: &Value, model_name: &str) -> Value {
    let mut object = entry.as_object().cloned().unwrap_or_default();
    for key in ["model", "slug", "id", "name"] {
        object.insert(key.to_string(), Value::String(model_name.to_string()));
    }
    if !object.contains_key("displayName") {
        let display = object
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(model_name);
        object.insert(
            "displayName".to_string(),
            Value::String(display.to_string()),
        );
    }
    if !object.contains_key("display_name") {
        let display = object
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(model_name);
        object.insert(
            "display_name".to_string(),
            Value::String(display.to_string()),
        );
    }
    object.insert("hidden".to_string(), Value::Bool(false));
    Value::Object(object)
}

/// Revalidate the listener and install only on destinations selected by the guardian.
pub(crate) async fn try_inject_on_guardian_targets(
    catalog: &CodexModelCatalogProjection,
    port: u16,
    websocket_urls: &[&str],
) -> Option<CodexModelPickerUnlockResult> {
    if !websocket_urls
        .iter()
        .any(|url| cdp_websocket_endpoint(url, port).is_some())
    {
        return None;
    }
    let discovery = discover_codex_page_targets_at_ports(Some(&[port])).await;
    try_inject_on_discovered_targets(catalog, &discovery, false, Some(websocket_urls)).await
}

async fn try_inject_on_discovered_targets(
    catalog: &CodexModelCatalogProjection,
    discovery: &CodexCdpDiscovery,
    catalog_released: bool,
    websocket_urls: Option<&[&str]>,
) -> Option<CodexModelPickerUnlockResult> {
    let mut selected_urls: Option<HashSet<&str>> =
        websocket_urls.map(|urls| urls.iter().copied().collect());
    let launch_timezone =
        crate::codex_egress_timezone::resolve_launch_timezone(&crate::settings::get_settings());
    for (port, targets) in &discovery.pages_by_port {
        let script = build_model_picker_unlock_script_with_state(catalog, catalog_released);
        let mut injected_target = None;
        let mut compatibility_evidence = CodexAppCompatibilityEvidence::default();
        for target in targets {
            let Some(websocket_url) = target.web_socket_debugger_url.as_deref().filter(|url| {
                selected_urls
                    .as_mut()
                    .is_none_or(|selected| selected.remove::<str>(url))
            }) else {
                continue;
            };
            if let Ok(evidence) =
                install_script(websocket_url, &script, launch_timezone.as_deref()).await
            {
                if evidence.model_count != catalog.model_names.len() {
                    continue;
                }
                compatibility_evidence = evidence;
                injected_target.get_or_insert(target);
            }
        }
        let Some(target) = injected_target else {
            continue;
        };
        let diagnostics = compatibility_evidence.catalog_diagnostics.as_ref();
        log::info!(
            "Codex picker catalog payload installed: models={}, reasoning_models={:?}, max_models={:?}, ultra_models={:?}, reasoning_query_caches={:?}, app_server_ready={}, picker_diagnostics={:?}, preserved_previous_payload={}, catalog_fingerprint={}, runtime_fingerprint={}",
            catalog.model_names.len(),
            diagnostics.map(|value| value.reasoning_model_count),
            diagnostics.map(|value| value.max_effort_model_count),
            diagnostics.map(|value| value.ultra_effort_model_count),
            compatibility_evidence.reasoning_query_cache_count,
            compatibility_evidence.app_server_patch_installed,
            compatibility_evidence
                .picker_diagnostics
                .as_ref()
                .map(|diagnostics| (diagnostics.status, diagnostics.counts())),
            compatibility_evidence.catalog_payload_preserved,
            catalog.fingerprint(),
            codex_renderer_runtime_fingerprint(),
        );
        return Some(CodexModelPickerUnlockResult {
            attempted_ports: discovery.attempted_ports.clone(),
            debug_port: Some(*port),
            target_id: Some(target.id.clone()),
            target_title: Some(target.title.clone()),
            target_url: Some(target.url.clone()),
            model_count: catalog.model_names.len(),
            model_names: catalog.model_names.clone(),
            injected: true,
            launched: false,
            codex_executable: detect_running_codex_desktop()
                .await
                .ok()
                .flatten()
                .map(|path| path.display().to_string()),
            history_sync_requested: compatibility_evidence.history_sync_requested,
            history_catalog_complete: compatibility_evidence.history_catalog_complete,
            history_catalog_count: compatibility_evidence.history_catalog_count,
            all_provider_history_patched: compatibility_evidence.all_provider_history_patched,
            history_refresh_requested: compatibility_evidence.history_refresh_requested,
            message: if !catalog.catalog_available {
                "Codex App compatibility layer was injected, but no usable CCSwitch catalog was available; existing native model data was left untouched until the catalog can be loaded.".to_string()
            } else if !compatibility_evidence.app_server_patch_installed
                && !catalog.model_names.is_empty()
            {
                "Codex App compatibility layer was installed; local app-server discovery and model picker verification are still pending. The guardian will continue checking without restarting Codex.".to_string()
            } else if !compatibility_evidence
                .picker_diagnostics
                .as_ref()
                .is_some_and(|diagnostics| {
                    matches!(
                        diagnostics.status,
                        CodexModelPickerReadiness::Ready | CodexModelPickerReadiness::NotRequired
                    )
                })
            {
                "Codex App compatibility layer was installed, but live model picker readiness has not been verified. Installation alone does not prove that Max and Ultra are visible; the guardian will continue checking.".to_string()
            } else if compatibility_evidence.all_provider_history_patched {
                "Codex App compatibility layer was injected; all-provider history queries were restored and the native history catalog was refreshed without rewriting history data.".to_string()
            } else if compatibility_evidence.history_sync_requested {
                "Codex App compatibility layer was injected; the native history catalog sync was requested and model visibility was refreshed.".to_string()
            } else {
                "Codex App compatibility layer was injected, but the all-provider history query patch was not installed in this renderer; model visibility was refreshed without rewriting history metadata.".to_string()
            },
        });
    }
    None
}

const CDP_LOOPBACK_ENDPOINTS: [IpAddr; 2] = [
    IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
];

#[cfg(any(target_os = "windows", test))]
const MAX_CODEX_CDP_DISCOVERY_PORTS: usize = 16;

/// 查询 CDP 页面 target。
fn codex_cdp_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        // Transport provenance would be false after following a redirect.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CDP_HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("failed to build CDP client: {error}"))
}

async fn run_codex_native_query<T: Send + 'static>(
    query: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    // Child deadlines are enforced by the shared runner. Offload native queries
    // rather than blocking the guardian/CDP executor while that deadline elapses.
    tokio::task::spawn_blocking(query).await.ok()
}

async fn read_cdp_targets(
    client: &reqwest::Client,
    debug_port: u16,
    endpoint: IpAddr,
) -> Result<Vec<CdpTarget>, String> {
    let address = std::net::SocketAddr::new(endpoint, debug_port);
    let url = format!("http://{address}/json");
    client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("{url}: {error}"))?
        .error_for_status()
        .map_err(|error| format!("{url}: {error}"))?
        .json::<Vec<CdpTarget>>()
        .await
        .map_err(|error| format!("{url}: invalid target JSON: {error}"))
}

#[derive(Default)]
pub(crate) struct CodexCdpDiscovery {
    pub(crate) pages_by_port: Vec<(u16, Vec<CdpTarget>)>,
    pub(crate) complete: bool,
    pub(crate) pending_port: Option<u16>,
    attempted_ports: Vec<u16>,
}

impl CodexCdpDiscovery {
    fn page_port(&self) -> Option<u16> {
        self.pages_by_port.first().map(|(port, _)| *port)
    }
}

pub(crate) async fn discover_codex_page_targets() -> CodexCdpDiscovery {
    discover_codex_page_targets_at_ports(None).await
}

async fn discover_codex_page_targets_at_ports(ports: Option<&[u16]>) -> CodexCdpDiscovery {
    #[cfg(target_os = "windows")]
    {
        let Ok(client) = codex_cdp_http_client() else {
            return CodexCdpDiscovery::default();
        };
        discover_cdp_targets_with_snapshots(
            ports,
            read_windows_cdp_listener_snapshot,
            |port, endpoint| read_cdp_targets(&client, port, endpoint),
        )
        .await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let Ok(client) = codex_cdp_http_client() else {
            return CodexCdpDiscovery::default();
        };
        let ports = ports.unwrap_or(&[9222, 9223, DEFAULT_CODEX_DEBUG_PORT, 9230, 9231]);
        discover_cdp_targets_on_unix_ports(
            ports,
            |port| async move {
                run_codex_native_query(move || probe_unix_cdp_listener(port))
                    .await
                    .ok_or(())?
            },
            |port, endpoint| read_cdp_targets(&client, port, endpoint),
        )
        .await
    }
}

#[cfg(any(not(target_os = "windows"), test))]
async fn discover_cdp_targets_on_unix_ports<S, Q, H, R>(
    ports: &[u16],
    mut read_listener: S,
    read_targets: H,
) -> CodexCdpDiscovery
where
    S: FnMut(u16) -> Q,
    Q: std::future::Future<Output = Result<Option<Vec<u32>>, ()>>,
    H: Fn(u16, IpAddr) -> R,
    R: std::future::Future<Output = Result<Vec<CdpTarget>, String>>,
{
    let mut discovery = CodexCdpDiscovery {
        complete: true,
        attempted_ports: ports.to_vec(),
        ..Default::default()
    };
    for &port in ports {
        let owners = match read_listener(port).await {
            Ok(Some(owners)) => owners,
            Ok(None) => continue,
            Err(()) => {
                discovery.complete = false;
                continue;
            }
        };
        // The Unix native query verifies every listener on the port. Keep
        // the shared transport checks binding each target to its HTTP origin.
        let pages = list_cdp_targets_with_endpoint_checks(
            port,
            |_| futures::future::ready(true),
            |endpoint| read_targets(port, endpoint),
        )
        .await;
        match pages {
            Ok(pages) => {
                if read_listener(port).await == Ok(Some(owners)) {
                    discovery.pages_by_port.push((port, pages));
                } else {
                    discovery.complete = false;
                }
            }
            Err(_) => {
                discovery.pending_port.get_or_insert(port);
                discovery.complete = false;
            }
        }
    }
    discovery
}

#[cfg(any(target_os = "windows", test))]
async fn discover_cdp_targets_with_snapshots<S, Q, H, R>(
    ports: Option<&[u16]>,
    mut read_snapshot: S,
    read_targets: H,
) -> CodexCdpDiscovery
where
    S: FnMut(Option<Vec<u16>>) -> Q,
    Q: std::future::Future<Output = Option<WindowsCdpListenerSnapshot>>,
    H: Fn(u16, IpAddr) -> R,
    R: std::future::Future<Output = Result<Vec<CdpTarget>, String>>,
{
    // Bound native discovery work independently of the number of candidate ports.
    let Some(before_http) = read_snapshot(ports.map(<[u16]>::to_vec)).await else {
        return CodexCdpDiscovery::default();
    };
    let (mut attempted_ports, mut complete) = before_http.verified_ports();
    if attempted_ports.len() > MAX_CODEX_CDP_DISCOVERY_PORTS {
        attempted_ports.truncate(MAX_CODEX_CDP_DISCOVERY_PORTS);
        complete = false;
    }
    let mut discovery = CodexCdpDiscovery {
        attempted_ports,
        complete,
        ..Default::default()
    };
    let verification = &before_http;
    let read_targets = &read_targets;
    let found = futures::future::join_all(discovery.attempted_ports.iter().copied().map(
        |port| async move {
            let pages = list_cdp_targets_with_endpoint_checks(
                port,
                |endpoint| {
                    futures::future::ready(verification.verified_owners(port, endpoint).is_some())
                },
                |endpoint| read_targets(port, endpoint),
            )
            .await;
            (port, pages)
        },
    ))
    .await;
    let mut discovered = Vec::new();
    for (port, pages) in found {
        match pages {
            Ok(pages) => discovered.push((port, pages)),
            Err(_) => {
                discovery.pending_port.get_or_insert(port);
                discovery.complete = false;
            }
        }
    }
    if discovered.is_empty() {
        return discovery;
    }
    let successful_ports = discovered.iter().map(|(port, _)| *port).collect();
    let Some(after_http) = read_snapshot(Some(successful_ports)).await else {
        discovery.complete = false;
        return discovery;
    };
    discovered.retain(|(port, pages)| {
        // The shared target picker accepts pages from a single HTTP origin per port.
        let verified = pages
            .first()
            .and_then(|page| page.source_endpoint)
            .is_some_and(|endpoint| {
                before_http
                    .verified_owners(*port, endpoint)
                    .is_some_and(|owners| {
                        after_http.verified_owners(*port, endpoint) == Some(owners)
                    })
            });
        discovery.complete &= verified;
        verified
    });
    discovery.pages_by_port = discovered;
    discovery
}

async fn list_cdp_targets_with_endpoint_checks<V, F, T, U>(
    debug_port: u16,
    mut verify_listener: V,
    mut read_targets: F,
) -> Result<Vec<CdpTarget>, String>
where
    V: FnMut(IpAddr) -> U,
    F: FnMut(IpAddr) -> T,
    T: std::future::Future<Output = Result<Vec<CdpTarget>, String>>,
    U: std::future::Future<Output = bool>,
{
    let mut errors = Vec::new();
    for endpoint in CDP_LOOPBACK_ENDPOINTS {
        // An unknown IPv4 owner cannot authorize HTTP or a WebSocket there,
        // but must not prevent trying a separately verified IPv6 endpoint.
        if !verify_listener(endpoint).await {
            errors.push(format!("{endpoint}: CDP listener ownership is unverified"));
            continue;
        }
        match read_targets(endpoint).await {
            Ok(mut targets) => {
                for target in &mut targets {
                    target.source_endpoint = Some(endpoint);
                }
                match pick_codex_page_targets_with_endpoint_identity(&targets, debug_port, |_| true)
                {
                    Ok(targets) => return Ok(targets),
                    Err(error) => errors.push(format!("{endpoint}: {error}")),
                }
            }
            Err(error) => errors.push(error),
        }
    }
    Err(errors.join("; "))
}

/// Return only a concrete loopback WebSocket transport, never a DNS alias.
fn cdp_websocket_endpoint(websocket_url: &str, debug_port: u16) -> Option<IpAddr> {
    let url = url::Url::parse(websocket_url).ok()?;
    if url.scheme() != "ws"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() != Some(debug_port)
    {
        return None;
    }
    let address = match url.host()? {
        url::Host::Ipv4(address) => IpAddr::V4(address),
        url::Host::Ipv6(address) => IpAddr::V6(address),
        url::Host::Domain(_) => return None,
    };
    address.is_loopback().then_some(address)
}

#[cfg(test)]
fn cdp_websocket_url_is_local(websocket_url: &str, debug_port: u16) -> bool {
    cdp_websocket_endpoint(websocket_url, debug_port).is_some()
}

#[cfg(test)]
fn pick_codex_page_targets(
    targets: &[CdpTarget],
    debug_port: u16,
) -> Result<Vec<CdpTarget>, String> {
    pick_codex_page_targets_with_endpoint_identity(targets, debug_port, |endpoint| {
        codex_debug_endpoint_has_verified_desktop_listener(debug_port, endpoint)
    })
}

#[cfg(test)]
fn pick_codex_page_targets_with_listener_identity(
    targets: &[CdpTarget],
    debug_port: u16,
    verified_listener: bool,
) -> Result<Vec<CdpTarget>, String> {
    pick_codex_page_targets_with_endpoint_identity(targets, debug_port, |_| verified_listener)
}

fn pick_codex_page_targets_with_endpoint_identity(
    targets: &[CdpTarget],
    debug_port: u16,
    mut verify_listener: impl FnMut(IpAddr) -> bool,
) -> Result<Vec<CdpTarget>, String> {
    let mut verified_endpoints = HashMap::new();
    let mut codex_pages = Vec::new();
    for target in targets {
        let Some(endpoint) = target.source_endpoint else {
            continue;
        };
        if target.target_type != "page"
            || !target_matches_codex_desktop(target, true)
            || target
                .web_socket_debugger_url
                .as_deref()
                .is_none_or(|url| cdp_websocket_endpoint(url, debug_port) != Some(endpoint))
        {
            continue;
        }
        // Recheck native ownership after discovery. A title or the other
        // loopback family's verified owner is never transport authority.
        let verified = *verified_endpoints
            .entry(endpoint)
            .or_insert_with(|| verify_listener(endpoint));
        if verified {
            codex_pages.push(target.clone());
        }
    }
    if !codex_pages.is_empty() {
        return Ok(codex_pages);
    }
    Err("No Codex Desktop page target was found on CDP port".to_string())
}

/// 判断 CDP target 是否明确指向 Codex Desktop，兼容当前 packaged shell URL。
fn target_matches_codex_desktop(target: &CdpTarget, verified_listener: bool) -> bool {
    let Ok(url) = url::Url::parse(&target.url) else {
        return false;
    };
    if !matches!(url.scheme(), "app" | "file") {
        return false;
    }
    // The current packaged Desktop shell serves its renderer from the
    // scheme-relative `app://-/index.html` URL. Its document title is the
    // active task title, so it does not contain a stable "Codex" marker.
    let title = target.title.to_ascii_lowercase();
    title.contains("codex")
        || (verified_listener
            && url.scheme() == "app"
            && url.host_str() == Some("-")
            && matches!(url.path(), "/" | "/index.html"))
}

#[cfg(test)]
fn parse_cdp_listener_process_ids(output: &str) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.strip_prefix('p').unwrap_or(line).parse::<u32>().ok()
        })
        .filter(|pid| *pid != 0)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
fn cdp_listener_belongs_to_verified_codex_shell(
    listener_pids: &[u32],
    processes: &[crate::commands::CodexAppServerProcessDiagnostics],
) -> bool {
    !listener_pids.is_empty()
        && listener_pids.iter().all(|pid| {
            processes
                .iter()
                .any(|process| !process.is_app_server && process.pid == *pid)
        })
}

#[cfg(test)]
fn cdp_listener_queries_verify_codex_shell(
    listener_output: Option<&str>,
    processes: Option<&[crate::commands::CodexAppServerProcessDiagnostics]>,
) -> bool {
    let (Some(listener_output), Some(processes)) = (listener_output, processes) else {
        return false;
    };
    let listener_pids = parse_cdp_listener_process_ids(listener_output);
    // A declared launch port does not establish that the shell bound the port.
    // Unknown ownership must not authorize a generic Electron renderer target.
    cdp_listener_belongs_to_verified_codex_shell(&listener_pids, processes)
}

#[cfg(any(target_os = "windows", test))]
fn cdp_listener_address_covers_endpoint(listener: IpAddr, endpoint: IpAddr) -> bool {
    if listener == endpoint {
        return true;
    }
    match (listener, endpoint) {
        (IpAddr::V4(listener), IpAddr::V4(_)) => listener.is_unspecified(),
        (IpAddr::V6(listener), IpAddr::V4(endpoint)) => {
            // Without native IPV6_V6ONLY evidence, :: may accept IPv4 too.
            listener.is_unspecified()
                || listener
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_unspecified() || mapped == endpoint)
        }
        (IpAddr::V6(listener), IpAddr::V6(_)) => listener.is_unspecified(),
        (IpAddr::V4(_), IpAddr::V6(_)) => false,
    }
}

#[cfg(test)]
fn cdp_endpoint_listener_queries_verify_codex_shell(
    listener_output: Option<&str>,
    processes: Option<&[crate::commands::CodexAppServerProcessDiagnostics]>,
    endpoint: IpAddr,
) -> bool {
    let (Some(listener_output), Some(processes)) = (listener_output, processes) else {
        return false;
    };
    if !endpoint.is_loopback() {
        return false;
    }
    let mut listener_pids = BTreeSet::new();
    for line in listener_output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let Some((address, pid)) = line.split_once('|') else {
            return false;
        };
        let (Ok(address), Ok(pid)) = (address.parse::<IpAddr>(), pid.parse::<u32>()) else {
            return false;
        };
        if pid == 0 {
            return false;
        }
        if cdp_listener_address_covers_endpoint(address, endpoint) {
            listener_pids.insert(pid);
        }
    }
    cdp_listener_belongs_to_verified_codex_shell(
        &listener_pids.into_iter().collect::<Vec<_>>(),
        processes,
    )
}

#[cfg(any(target_os = "windows", test))]
struct WindowsCdpListenerSnapshot {
    listeners: HashMap<u16, Vec<(IpAddr, u32)>>,
    shells: HashMap<u32, Option<(String, String)>>,
}

#[cfg(any(target_os = "windows", test))]
impl WindowsCdpListenerSnapshot {
    fn parse(
        ports: Option<&[u16]>,
        listener_output: Option<&str>,
        processes: Option<&[crate::commands::CodexAppServerProcessDiagnostics]>,
    ) -> Option<Self> {
        let mut listeners: HashMap<u16, Vec<(IpAddr, u32)>> = HashMap::new();
        for line in listener_output?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let (port, owner) = line.split_once('|')?;
            let (address, pid) = owner.split_once('|')?;
            let port: u16 = port.parse().ok()?;
            let address: IpAddr = address
                .split_once('%')
                .filter(|(ip, scope)| ip.contains(':') && scope.parse::<u32>().is_ok())
                .map_or(address, |(ip, _)| ip)
                .parse()
                .ok()?;
            let pid: u32 = pid.parse().ok()?;
            if ports.is_some_and(|ports| !ports.contains(&port)) || port == 0 || pid == 0 {
                return None;
            }
            if CDP_LOOPBACK_ENDPOINTS
                .iter()
                .any(|endpoint| cdp_listener_address_covers_endpoint(address, *endpoint))
            {
                listeners.entry(port).or_default().push((address, pid));
            }
        }
        let shells = processes?
            .iter()
            .filter(|process| !process.is_app_server)
            .map(|process| {
                let identity = process
                    .executable_path
                    .as_ref()
                    .zip(process.started_at.as_ref())
                    .filter(|(path, start)| {
                        !path.is_empty()
                            && chrono::DateTime::parse_from_rfc3339(start).is_ok()
                            && process
                                .command_line
                                .as_ref()
                                .is_some_and(|line| !line.is_empty())
                    })
                    .map(|(path, start)| (path.clone(), start.clone()));
                (process.pid, identity)
            })
            .collect();
        Some(Self { listeners, shells })
    }

    fn verified_owners(&self, port: u16, endpoint: IpAddr) -> Option<Vec<(u32, &str, &str)>> {
        if !endpoint.is_loopback() {
            return None;
        }
        let owners: BTreeSet<u32> = self
            .listeners
            .get(&port)?
            .iter()
            .filter(|(address, _)| cdp_listener_address_covers_endpoint(*address, endpoint))
            .map(|(_, pid)| *pid)
            .collect();
        if owners.is_empty() {
            return None;
        }
        owners
            .into_iter()
            .map(|pid| {
                let (path, started_at) = self.shells.get(&pid)?.as_ref()?;
                Some((pid, path.as_str(), started_at.as_str()))
            })
            .collect()
    }

    fn verified_ports(&self) -> (Vec<u16>, bool) {
        let mut ports = Vec::new();
        let mut complete = true;
        for (&port, listeners) in &self.listeners {
            let mut verified = false;
            for endpoint in CDP_LOOPBACK_ENDPOINTS {
                if self.verified_owners(port, endpoint).is_some() {
                    verified = true;
                } else if listeners.iter().any(|(address, pid)| {
                    self.shells.contains_key(pid)
                        && cdp_listener_address_covers_endpoint(*address, endpoint)
                }) {
                    // Ambiguous or unreadable owner for a Codex listener.
                    complete = false;
                }
            }
            if verified {
                ports.push(port);
            }
        }
        ports.sort_unstable();
        (ports, complete)
    }
}

#[cfg(all(target_os = "windows", test))]
fn codex_cdp_listener_query_script(debug_port: u16) -> String {
    codex_cdp_listener_query_script_with_output(
        &format!("-LocalPort {debug_port}"),
        "$listeners | ForEach-Object { '{0}|{1}' -f $_.LocalAddress, $_.OwningProcess }",
    )
}

#[cfg(target_os = "windows")]
fn codex_cdp_listener_snapshot_query_script(ports: Option<&[u16]>) -> String {
    // Filter after enumeration so missing ports in the batch cannot generate a partial CIM query.
    let filter = ports.map_or_else(String::new, |ports| {
        let ports = ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!(" | Where-Object {{ @({ports}) -contains $_.LocalPort }}")
    });
    let output = format!("$listeners{filter} | ForEach-Object {{ '{{0}}|{{1}}|{{2}}' -f $_.LocalPort, $_.LocalAddress, $_.OwningProcess }}");
    codex_cdp_listener_query_script_with_output("", &output)
}

#[cfg(target_os = "windows")]
fn codex_cdp_listener_query_script_with_output(port_argument: &str, output: &str) -> String {
    format!(
        r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$listenerErrors = @()
$listeners = @(Get-NetTCPConnection -State Listen {port_argument} -ErrorAction SilentlyContinue -ErrorVariable listenerErrors)
if (@($listenerErrors | Where-Object {{ $_.CategoryInfo.Category -ne 'ObjectNotFound' }}).Count -gt 0 -or ($listenerErrors.Count -gt 0 -and $listeners.Count -gt 0)) {{ throw 'listener_query_failed' }}
{output}
"#
    )
}

#[cfg(target_os = "windows")]
async fn read_windows_cdp_listener_snapshot(
    ports: Option<Vec<u16>>,
) -> Option<WindowsCdpListenerSnapshot> {
    let script = codex_cdp_listener_snapshot_query_script(ports.as_deref());
    let (processes, listeners) = tokio::join!(
        run_codex_native_query(crate::commands::query_codex_processes),
        run_codex_native_query(move || run_windows_cdp_listener_query(&script)),
    );
    let (processes, process_error) = processes?;
    let listeners = listeners.flatten()?;
    WindowsCdpListenerSnapshot::parse(
        ports.as_deref(),
        Some(&listeners),
        process_error.is_none().then_some(processes.as_slice()),
    )
}

// The remote owner flow does its own exact endpoint and config revalidation.
// Supply the same verified candidates, including both address families.
async fn verified_codex_debug_listener_ports() -> Option<Vec<u16>> {
    #[cfg(target_os = "windows")]
    {
        let (ports, complete) = read_windows_cdp_listener_snapshot(None)
            .await?
            .verified_ports();
        (complete && ports.len() <= MAX_CODEX_CDP_DISCOVERY_PORTS).then_some(ports)
    }
    #[cfg(not(target_os = "windows"))]
    None
}

#[cfg(target_os = "windows")]
fn run_windows_cdp_listener_query(script: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut command = crate::powershell::command();
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x08000000);
    let output = command_output_with_timeout(&mut command, CODEX_NATIVE_QUERY_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(all(target_os = "windows", test))]
fn codex_debug_endpoint_has_verified_desktop_listener(debug_port: u16, endpoint: IpAddr) -> bool {
    let (processes, error) = crate::commands::query_codex_processes();
    let listener_output =
        run_windows_cdp_listener_query(&codex_cdp_listener_query_script(debug_port));
    cdp_endpoint_listener_queries_verify_codex_shell(
        listener_output.as_deref(),
        error.is_none().then_some(processes.as_slice()),
        endpoint,
    )
}

#[cfg(all(not(target_os = "windows"), test))]
fn codex_debug_endpoint_has_verified_desktop_listener(debug_port: u16, endpoint: IpAddr) -> bool {
    endpoint.is_loopback() && matches!(probe_unix_cdp_listener(debug_port), Ok(Some(_)))
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn parse_unix_cdp_listener_pids(
    status: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<Vec<u32>, ()> {
    let stdout = std::str::from_utf8(stdout).map_err(|_| ())?.trim();
    if !stderr.is_empty() {
        return Err(());
    }
    match (status, stdout.is_empty()) {
        // lsof reports no matching entries with exit status 1 and no output.
        (Some(0 | 1), true) => Ok(Vec::new()),
        (Some(0), false) => stdout
            .lines()
            .map(|line| {
                line.strip_prefix('p')
                    .and_then(|pid| pid.parse::<u32>().ok())
                    .filter(|pid| *pid != 0)
                    .ok_or(())
            })
            .collect::<Result<BTreeSet<_>, _>>()
            .map(|pids| pids.into_iter().collect()),
        _ => Err(()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn confirm_linux_cdp_listener_absence(
    debug_port: u16,
    tcp4: impl std::io::BufRead,
    tcp6: impl std::io::BufRead,
    deadline: Instant,
) -> Result<Option<Vec<u32>>, ()> {
    fn require_no_listener(
        mut table: impl std::io::BufRead,
        debug_port: u16,
        address_width: usize,
        deadline: Instant,
    ) -> Result<(), ()> {
        let mut line = String::new();
        table.read_line(&mut line).map_err(|_| ())?;
        let mut columns = line.split_ascii_whitespace();
        if !line.ends_with('\n')
            || columns.next() != Some("sl")
            || columns.next() != Some("local_address")
            || !matches!(columns.next(), Some("rem_address" | "remote_address"))
            || columns.next() != Some("st")
        {
            return Err(());
        }
        loop {
            if Instant::now() >= deadline {
                return Err(());
            }
            line.clear();
            if table.read_line(&mut line).map_err(|_| ())? == 0 {
                return Ok(());
            }
            let mut fields = line.split_ascii_whitespace();
            let slot = fields.next().ok_or(())?;
            let local = fields.next().ok_or(())?;
            let remote = fields.next().ok_or(())?;
            let state = fields.next().ok_or(())?;
            let parse_address = |value: &str| {
                let (address, port) = value.split_once(':').ok_or(())?;
                if address.len() != address_width
                    || !address.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || port.len() != 4
                {
                    return Err(());
                }
                u16::from_str_radix(port, 16).map_err(|_| ())
            };
            if !line.ends_with('\n')
                || slot
                    .strip_suffix(':')
                    .and_then(|slot| slot.parse::<u32>().ok())
                    .is_none()
                || state.len() != 2
            {
                return Err(());
            }
            let port = parse_address(local)?;
            parse_address(remote)?;
            let state = u8::from_str_radix(state, 16).map_err(|_| ())?;
            if port == debug_port && state == 0x0a {
                return Err(());
            }
        }
    }

    // The kernel tables describe the current network namespace. A listener on either
    // family requires lsof ownership proof before HTTP, even on a non-loopback address.
    require_no_listener(tcp4, debug_port, 8, deadline)?;
    require_no_listener(tcp6, debug_port, 32, deadline)?;
    Ok(None)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_unix_cdp_listener(debug_port: u16) -> Result<Option<Vec<u32>>, ()> {
    let deadline = Instant::now() + CODEX_NATIVE_QUERY_TIMEOUT;
    // macOS GUI launches may omit the system administration tools from PATH.
    let lsof = if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let output = command_output_with_timeout(
        Command::new(lsof).args([
            "-nP",
            "-a",
            &format!("-iTCP:{debug_port}"),
            "-sTCP:LISTEN",
            "-Fp",
        ]),
        deadline.saturating_duration_since(Instant::now()),
    );
    #[cfg(target_os = "linux")]
    if output.is_none() && Instant::now() < deadline {
        use std::fs::File;
        use std::io::BufReader;
        let tcp4 = BufReader::new(File::open("/proc/self/net/tcp").map_err(|_| ())?);
        let tcp6 = BufReader::new(File::open("/proc/self/net/tcp6").map_err(|_| ())?);
        return confirm_linux_cdp_listener_absence(debug_port, tcp4, tcp6, deadline);
    }
    let output = output.ok_or(())?;
    let pids = parse_unix_cdp_listener_pids(output.status.code(), &output.stdout, &output.stderr)?;
    let mut codex_owners = 0;
    for &pid in &pids {
        let ps_field = |field| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(());
            }
            let output = command_output_with_timeout(
                Command::new("ps").args(["-p", &pid.to_string(), "-o", field]),
                remaining,
            )
            .ok_or(())?;
            if !output.status.success() || !output.stderr.is_empty() {
                return Err(());
            }
            let text = String::from_utf8(output.stdout).map_err(|_| ())?;
            if text.trim().is_empty() {
                return Err(());
            }
            Ok(text)
        };
        let args = ps_field("args=")?;
        if args.split_whitespace().any(|arg| {
            let arg = arg.trim_matches('"');
            arg == "--type" || arg.starts_with("--type=")
        }) {
            continue;
        }
        #[cfg(target_os = "linux")]
        let executable = std::fs::read_link(format!("/proc/{pid}/exe")).map_err(|_| ())?;
        #[cfg(target_os = "macos")]
        let executable = PathBuf::from(ps_field("comm=")?.trim());
        if is_codex_desktop_executable_path(&executable) {
            canonical_codex_desktop_executable_path(&executable).map_err(|_| ())?;
            codex_owners += 1;
        }
    }
    // Apply the same conservative all-port ownership requirement as before.
    match codex_owners {
        0 => Ok(None),
        count if count == pids.len() => Ok(Some(pids)),
        _ => Err(()),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn probe_unix_cdp_listener(_debug_port: u16) -> Result<Option<Vec<u32>>, ()> {
    Err(())
}

/// Patch the current document through CDP. New-document registrations are
/// session-scoped and disappear when this connection closes; the guardian
/// verifies the renderer marker and reapplies after navigation instead.
pub(crate) async fn install_script(
    websocket_url: &str,
    script: &str,
    timezone: Option<&str>,
) -> Result<CodexAppCompatibilityEvidence, String> {
    let (socket, _) = tokio::time::timeout(CDP_CONNECT_TIMEOUT, connect_async(websocket_url))
        .await
        .map_err(|_| "timed out connecting CDP websocket".to_string())?
        .map_err(|error| format!("failed to connect CDP websocket: {error}"))?;
    let mut session = CdpSession::new(socket);
    session.send_command(1, "Runtime.enable", json!({})).await?;
    if let Some(timezone) = timezone {
        // `TZ` is inherited by a directly launched Desktop/app-server process,
        // while Chromium has its own ICU timezone controller. Apply the same
        // user-selected IANA identifier to the renderer through the documented
        // CDP command as well. This remains best-effort so the experimental
        // override can never block the model/history compatibility layer.
        if let Err(error) = session
            .send_command(
                2,
                "Emulation.setTimezoneOverride",
                codex_timezone_override_parameters(timezone),
            )
            .await
        {
            log::warn!("Codex renderer timezone override was not applied: {error}");
        }
    }
    let evaluation = session
        .send_command(
            3,
            "Runtime.evaluate",
            json!({
                "expression": script,
                "awaitPromise": true,
                "returnByValue": true,
                "allowUnsafeEvalBlockedByCSP": true
            }),
        )
        .await?;
    codex_app_compatibility_evidence_from_evaluation(&evaluation)
}

pub(crate) fn codex_renderer_compatibility_probe_script(
    catalog: &CodexModelCatalogProjection,
) -> String {
    let payload = serde_json::to_string(catalog).unwrap_or_else(|_| "{}".to_string());
    let runtime_fingerprint = codex_renderer_runtime_fingerprint();
    let catalog_payload_selection_core = catalog_payload_selection_core_script();
    format!(
        r#"(() => {{
          const unavailable = {{
            current: false,
            pickerStatus: "unverified",
            appServerReady: false,
            pickerDiagnostics: null,
            composerEffortOptions: null,
            pickerVerificationIssues: ["runtime_not_current"],
          }};
          const state = window[{MODEL_PICKER_PATCH_KEY:?}];
          if (!state || state.rendererRuntimeFingerprint !== {runtime_fingerprint:?}
              || state.recoveryOnly === true || !state.interval || !state.messagePatchInstalled) return unavailable;
          {catalog_payload_selection_core}
          const expected = selectCatalogPayload(state.payload, {payload});
          if (JSON.stringify(state.payload) !== JSON.stringify(expected)) return unavailable;
          const appServerReady = state.appServerPatchInstalled === true;
          if (state.payload?.catalogAvailable !== true)
            return {{
              current: true,
              pickerStatus: "unverified",
              appServerReady,
              pickerDiagnostics: null,
              composerEffortOptions: null,
              pickerVerificationIssues: ["catalog_unavailable"],
            }};
          let pickerStatus = appServerReady ? "unverified" : "pending";
          let pickerDiagnostics = null;
          const pickerVerificationIssues = [];
          const pushIssue = (issue) => {{
            if (!pickerVerificationIssues.includes(issue)) pickerVerificationIssues.push(issue);
          }};
          const count = (value) => Number.isSafeInteger(value) && value >= 0 ? value : 0;
          if (typeof state.readCodexModelPickerDiagnostics !== "function") {{
            pickerStatus = "unverified";
            pushIssue("diagnostics_unavailable");
          }} else {{
            try {{
              const observed = state.readCodexModelPickerDiagnostics();
              if (!observed || typeof observed !== "object") throw new Error("invalid_picker_diagnostics");
              const observedStatus = observed.status;
              const validStatus = ["ready", "pending", "error", "mismatch", "unverified", "not_required"].includes(observedStatus);
              pickerStatus = validStatus ? observedStatus : "unverified";
              if (!validStatus) pushIssue("diagnostics_unavailable");
              const diagnosticCountKeys = [
                "pickerObserverCount",
                "successObserverCount",
                "errorObserverCount",
                "pendingObserverCount",
                "unsupportedObserverCount",
                "unreadableObserverCount",
                "nativeVisibilityUnverifiedObserverCount",
                "booleanControlUnverifiedModelCount",
                "booleanControlReadyModelCount",
                "booleanControlNotObservedModelCount",
                "effortMismatchCount",
                "flagMismatchCount",
                "missingMaxModelCount",
                "missingUltraModelCount",
                "selectedMaxModelCount",
                "selectedUltraModelCount",
              ];
              const hasMalformedCount = diagnosticCountKeys.some((key) =>
                (Object.prototype.hasOwnProperty.call(observed, key) ||
                  observed[key] !== undefined) &&
                (!Number.isSafeInteger(observed[key]) || observed[key] < 0)
              );
              pickerDiagnostics = {{
                pickerObserverCount: count(observed.pickerObserverCount),
                successObserverCount: count(observed.successObserverCount),
                errorObserverCount: count(observed.errorObserverCount),
                pendingObserverCount: count(observed.pendingObserverCount),
                unsupportedObserverCount: count(observed.unsupportedObserverCount),
                unreadableObserverCount: count(observed.unreadableObserverCount),
                nativeVisibilityUnverifiedObserverCount: count(observed.nativeVisibilityUnverifiedObserverCount),
                booleanControlUnverifiedModelCount: count(observed.booleanControlUnverifiedModelCount),
                booleanControlReadyModelCount: count(observed.booleanControlReadyModelCount),
                booleanControlNotObservedModelCount: count(observed.booleanControlNotObservedModelCount),
                effortMismatchCount: count(observed.effortMismatchCount),
                flagMismatchCount: count(observed.flagMismatchCount),
                missingMaxModelCount: count(observed.missingMaxModelCount),
                missingUltraModelCount: count(observed.missingUltraModelCount),
                selectedMaxModelCount: count(observed.selectedMaxModelCount),
                selectedUltraModelCount: count(observed.selectedUltraModelCount),
              }};
              if (pickerStatus !== "not_required" &&
                  (!Object.prototype.hasOwnProperty.call(observed, "nativeVisibilityUnverifiedObserverCount") ||
                   !Number.isSafeInteger(observed.nativeVisibilityUnverifiedObserverCount) ||
                   observed.nativeVisibilityUnverifiedObserverCount < 0)) {{
                if (pickerStatus === "ready") pickerStatus = "unverified";
                pushIssue("diagnostics_unavailable");
              }}
              if (hasMalformedCount) {{
                if (pickerStatus === "ready") pickerStatus = "unverified";
                pushIssue("diagnostics_unavailable");
              }}
              if (pickerDiagnostics.pickerObserverCount === 0 && pickerStatus !== "not_required")
                pushIssue("observer_not_found");
              if (pickerStatus === "pending" || pickerDiagnostics.pendingObserverCount > 0)
                pushIssue("observer_pending");
              if (pickerStatus === "error" || pickerDiagnostics.errorObserverCount > 0)
                pushIssue("observer_error");
              if (pickerDiagnostics.unsupportedObserverCount > 0)
                pushIssue("observer_unsupported");
              if (pickerDiagnostics.unreadableObserverCount > 0)
                pushIssue("observer_unreadable");
              if (pickerDiagnostics.nativeVisibilityUnverifiedObserverCount > 0)
                pushIssue("native_visibility_unverified");
              if (pickerDiagnostics.booleanControlUnverifiedModelCount > 0)
                pushIssue("boolean_control_unverified");
              if (pickerDiagnostics.effortMismatchCount > 0)
                pushIssue("effort_mismatch");
              if (pickerDiagnostics.flagMismatchCount > 0)
                pushIssue("flag_mismatch");
              if (pickerVerificationIssues.length && pickerStatus === "ready")
                pickerStatus = "unverified";
            }} catch {{
              pickerStatus = "unverified";
              pickerDiagnostics = null;
              pushIssue("diagnostics_unavailable");
            }}
          }}
          if (pickerStatus === "not_required" &&
              (!Array.isArray(state.payload.modelNames) || state.payload.modelNames.length !== 0)) {{
            pickerStatus = "unverified";
            pushIssue("observer_not_found");
          }}
          let composerEffortOptions = null;
          try {{
            const options = state.readCodexComposerEffortOptions?.();
            if (typeof options?.model === "string" && options.model.trim() &&
                Array.isArray(options.efforts) &&
                options.efforts.every((effort) => typeof effort === "string" && effort.trim()) &&
                typeof options.catalogDeclaresMax === "boolean") {{
              composerEffortOptions = {{
                model: options.model,
                efforts: options.efforts,
                catalogDeclaresMax: options.catalogDeclaresMax,
              }};
            }}
          }} catch {{}}
          // The model picker can bind directly to its initialized query cache.
          // Fresh observer diagnostics prove its projection independently of
          // the separately authorized continuation/request-client hook.
          return {{
            current: true,
            pickerStatus,
            appServerReady,
            pickerDiagnostics,
            composerEffortOptions,
            pickerVerificationIssues,
          }};
        }})()"#
    )
}

pub(crate) async fn inspect_codex_renderer_compatibility(
    websocket_url: &str,
    probe_script: &str,
) -> Result<CodexRendererCompatibilityObservation, String> {
    let evaluation = evaluate_cdp_expression(websocket_url, probe_script).await?;
    // A failed read is not an observation that the installed runtime is stale.
    // Preserve that distinction so the guardian does not replace a working
    // renderer compatibility layer during a transient CDP evaluation failure.
    if evaluation.pointer("/result/exceptionDetails").is_some() {
        return Err("Codex renderer compatibility evaluation failed".to_string());
    }
    let value = evaluation
        .pointer("/result/result/value")
        .ok_or_else(|| "Codex renderer returned no compatibility observation".to_string())?;
    let observation: CodexRendererCompatibilityObservation = serde_json::from_value(value.clone())
        .map_err(|_| "Codex renderer returned an invalid compatibility observation".to_string())?;
    if !observation.current && observation.picker_verification_issues.is_empty() {
        // Preserve the historical fail-closed behavior for malformed/stale
        // responses, while retaining an explicit runtime_not_current reason
        // returned by the probe for guardian diagnostics.
        return Ok(CodexRendererCompatibilityObservation::default());
    }
    // Currentness and strict status/field decoding remain fail-closed. A fresh
    // picker observation may be ready via its query cache even when no request
    // client is authorized; app_server_ready is independent telemetry only.
    Ok(observation)
}

fn codex_model_picker_release_script(model_provider: Option<&str>) -> String {
    let provider = serde_json::to_string(&model_provider).unwrap_or_else(|_| "null".to_string());
    let release_core = include_str!("resources/codex_desktop/model_picker_release.js");
    format!(
        r#"(() => {{
      const state = window[{MODEL_PICKER_PATCH_KEY:?}];
      if (!state) return true;
      {release_core}
      return releaseCodexModelPicker({provider});
    }})()"#
    )
}

pub(crate) async fn deactivate_codex_model_picker(
    websocket_url: &str,
    model_provider: Option<&str>,
) -> Result<bool, String> {
    let evaluation = evaluate_cdp_expression(
        websocket_url,
        &codex_model_picker_release_script(model_provider),
    )
    .await?;
    Ok(evaluation
        .pointer("/result/result/value")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

fn codex_timezone_override_parameters(timezone: &str) -> Value {
    json!({ "timezoneId": timezone })
}

/// 从 CDP `Runtime.evaluate` 结果中提取原生历史同步状态，并把脚本异常转为明确错误。
fn codex_app_compatibility_evidence_from_evaluation(
    evaluation: &Value,
) -> Result<CodexAppCompatibilityEvidence, String> {
    if let Some(exception) = evaluation
        .get("result")
        .and_then(|result| result.get("exceptionDetails"))
    {
        return Err(format!(
            "Codex App compatibility script failed: {exception}"
        ));
    }
    let value = evaluation
        .pointer("/result/result/value")
        .ok_or_else(|| "Codex App compatibility script returned no value".to_string())?;
    if value.get("status").and_then(Value::as_str) != Some("ok") {
        return Err("Codex App compatibility script returned no success status".to_string());
    }
    if value.get("patchKey").and_then(Value::as_str) != Some(MODEL_PICKER_PATCH_KEY) {
        return Err("Codex App compatibility script returned an unexpected patch key".to_string());
    }
    let history_sync = value.get("historySync").unwrap_or(&Value::Null);
    let history_query_patch = value.get("historyQueryPatch").unwrap_or(&Value::Null);
    let history_hydration_failed = history_query_patch
        .pointer("/lineageHydration/failed")
        .and_then(Value::as_array)
        .is_some_and(|failures| !failures.is_empty());
    Ok(CodexAppCompatibilityEvidence {
        model_count: value
            .get("modelCount")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        catalog_diagnostics: value
            .get("catalogDiagnostics")
            .cloned()
            .and_then(|diagnostics| serde_json::from_value(diagnostics).ok()),
        picker_diagnostics: value
            .get("pickerDiagnostics")
            .cloned()
            .and_then(|diagnostics| serde_json::from_value(diagnostics).ok()),
        reasoning_query_cache_count: value
            .get("reasoningQueryCacheCount")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok()),
        catalog_payload_preserved: value
            .get("catalogPayloadPreserved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        app_server_patch_installed: value
            .get("appServerPatchInstalled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        history_sync_requested: history_sync
            .get("requested")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        history_catalog_complete: history_sync.get("complete").and_then(Value::as_bool),
        history_catalog_count: history_sync
            .get("afterCount")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok()),
        all_provider_history_patched: history_query_patch
            .get("patched")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        history_refresh_requested: history_query_patch
            .get("refreshRequested")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !history_hydration_failed,
    })
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexRuntimeTimezone {
    pub(crate) timezone: String,
    pub(crate) utc_offset: String,
}

fn codex_runtime_timezone_from_evaluation(
    evaluation: &Value,
) -> Result<CodexRuntimeTimezone, String> {
    if let Some(exception) = evaluation
        .get("result")
        .and_then(|result| result.get("exceptionDetails"))
    {
        return Err(format!(
            "Codex runtime timezone inspection failed: {exception}"
        ));
    }
    let value = evaluation
        .pointer("/result/result/value")
        .ok_or_else(|| "Codex runtime timezone inspection returned no value".to_string())?;
    let timezone = value
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|timezone| !timezone.is_empty())
        .ok_or_else(|| "Codex renderer did not report an IANA timezone".to_string())?;
    let minutes = value
        .get("utcOffsetMinutes")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Codex renderer did not report a UTC offset".to_string())?;
    let sign = if minutes < 0 { '-' } else { '+' };
    let absolute = minutes.unsigned_abs();
    Ok(CodexRuntimeTimezone {
        timezone: timezone.to_string(),
        utc_offset: format!("{sign}{:02}:{:02}", absolute / 60, absolute % 60),
    })
}

async fn evaluate_cdp_expression(websocket_url: &str, expression: &str) -> Result<Value, String> {
    evaluate_cdp_expression_if_authorized(websocket_url, expression, &|_| true)
        .await?
        .ok_or_else(|| "CDP expression authorization was revoked".to_string())
}

async fn evaluate_cdp_expression_if_authorized(
    websocket_url: &str,
    expression: &str,
    authorize: &(impl Fn(bool) -> bool + Sync),
) -> Result<Option<Value>, String> {
    evaluate_cdp_expression_with_options(websocket_url, expression, false, authorize).await
}

async fn evaluate_cdp_expression_with_options(
    websocket_url: &str,
    expression: &str,
    await_promise: bool,
    authorize: &(impl Fn(bool) -> bool + Sync),
) -> Result<Option<Value>, String> {
    if !authorize(false) {
        return Ok(None);
    }
    let mut session = connect_cdp_runtime(websocket_url).await?;
    // Recheck canonical authorization immediately before evaluating an expression
    // that could mutate the renderer.
    if !authorize(true) {
        return Ok(None);
    }
    session.evaluate(expression, await_promise).await.map(Some)
}

async fn connect_cdp_runtime(
    websocket_url: &str,
) -> Result<CdpSession<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>>, String> {
    let (socket, _) = tokio::time::timeout(CDP_CONNECT_TIMEOUT, connect_async(websocket_url))
        .await
        .map_err(|_| "timed out connecting CDP websocket".to_string())?
        .map_err(|error| format!("failed to connect CDP websocket: {error}"))?;
    let mut session = CdpSession::new(socket);
    session.send_command(1, "Runtime.enable", json!({})).await?;
    Ok(session)
}

/// Read the timezone from a currently running Codex renderer. This verifies the
/// child-process `TZ` result instead of inferring it from Windows settings.
pub(crate) async fn inspect_codex_runtime_timezone() -> Result<CodexRuntimeTimezone, String> {
    let discovery = discover_codex_page_targets().await;
    let expression = r#"(() => ({
      timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      utcOffsetMinutes: -new Date().getTimezoneOffset()
    }))()"#;
    let mut errors = Vec::new();
    for (port, targets) in &discovery.pages_by_port {
        for target in targets {
            let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
                continue;
            };
            match evaluate_cdp_expression(websocket_url, expression).await {
                Ok(evaluation) => return codex_runtime_timezone_from_evaluation(&evaluation),
                Err(error) => errors.push(format!("port {port}: {error}")),
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let running = detect_running_codex_desktop().await?.is_some();
    Err(if running {
        codex_renderer_injection_failure_message(&discovery).to_string()
    } else {
        "Codex Desktop is not running".to_string()
    })
}

/// 轻量 CDP websocket 会话，只处理 request/response。
struct CdpSession<S> {
    socket: S,
    responses: HashMap<u64, Value>,
}

impl<S> CdpSession<S>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
    <S as futures::Sink<Message>>::Error: std::fmt::Display,
{
    fn new(socket: S) -> Self {
        Self {
            socket,
            responses: HashMap::new(),
        }
    }

    async fn evaluate(&mut self, expression: &str, await_promise: bool) -> Result<Value, String> {
        self.send_command(
            2,
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "awaitPromise": await_promise,
                "returnByValue": true,
                "allowUnsafeEvalBlockedByCSP": true
            }),
        )
        .await
    }

    /// 发送 CDP 命令并等待对应 id 的响应。
    async fn send_command(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.socket
            .send(Message::Text(
                json!({ "id": id, "method": method, "params": params })
                    .to_string()
                    .into(),
            ))
            .await
            .map_err(|error| format!("failed to send CDP command {method}: {error}"))?;
        tokio::time::timeout(CDP_COMMAND_TIMEOUT, self.wait_for_id(id, method))
            .await
            .map_err(|_| format!("timed out waiting for CDP command {method}"))?
    }

    /// 跳过无关 CDP 事件，直到拿到当前命令响应。
    async fn wait_for_id(&mut self, id: u64, method: &str) -> Result<Value, String> {
        loop {
            if let Some(response) = self.responses.remove(&id) {
                return cdp_command_result(response, method);
            }
            let Some(message) = self.socket.next().await else {
                return Err(format!("CDP websocket closed before {method} response"));
            };
            let message =
                message.map_err(|error| format!("failed to read CDP message: {error}"))?;
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| format!("failed to parse CDP message: {error}"))?;
            if let Some(response_id) = value.get("id").and_then(Value::as_u64) {
                if response_id == id {
                    return cdp_command_result(value, method);
                }
                self.responses.insert(response_id, value);
            }
        }
    }
}

/// 将 CDP error 响应转成普通错误。
fn cdp_command_result(response: Value, method: &str) -> Result<Value, String> {
    if let Some(error) = response.get("error") {
        Err(format!("CDP command {method} failed: {error}"))
    } else {
        Ok(response)
    }
}

/// 模型目录 patch 的可执行 JavaScript 核心。
///
/// 这段逻辑会同时嵌入 Codex renderer，并由 QuickJS 回归直接执行。任何字段写入都必须
/// 先通过明确的模型门特征；不能把 React Fiber、Intl context 或普通 API 对象当成模型
/// 容器遍历和改写。
fn model_picker_patch_core_script() -> &'static str {
    include_str!("resources/codex_desktop/model_picker_core.js")
}

/// The V5 renderer patch accidentally added model-whitelist fields to every
/// Statsig dynamic config instead of only the model catalog config. When those
/// fields reached Guardian V2, the bundled app-server rejected the request as
/// an invalid `FeatureToml` even though the on-disk `config.toml` was valid.
/// Keep the repair and exact-error fallback independent from model/history code
/// so the compatibility boundary can be executed directly in QuickJS tests.
fn guardian_v2_compatibility_patch_core_script() -> &'static str {
    include_str!("resources/codex_desktop/guardian_v2_compatibility.js")
}

/// App-server 请求兼容核心，同时嵌入 renderer 并由 QuickJS 行为测试直接执行。
///
/// `thread/list` 继续显式查询所有 Provider；`thread/resume` 则以当前 live Provider
/// 覆盖历史线程保存的旧入口标签，使跨 Provider 历史在冷恢复后重新经过 CCSM Router。
fn app_server_request_normalization_core_script() -> &'static str {
    include_str!("resources/codex_desktop/app_server_request_normalization.js")
}

/// Codex Desktop refreshes thread metadata independently from the loaded transcript. After
/// `thread/revert`, the stable thread ID remains unchanged while `thread.path` moves to a new
/// rollout. An already loaded conversation can therefore retain the old rollout path and turns.
/// Rehydrate only idle conversations whose cached path is demonstrably stale; active turns are
/// deferred so the compatibility layer never interrupts live work.
fn history_lineage_hydration_core_script() -> &'static str {
    include_str!("resources/codex_desktop/history_lineage_hydration.js")
}

/// Locate real request clients from legacy signals or the current app-shared
/// scoped registry. Declared descriptors exclude RPC proxies, and retained app
/// scopes let each heartbeat observe a replaced client without scanning React.
fn app_server_module_client_discovery_core_script() -> &'static str {
    include_str!("resources/codex_desktop/client_discovery.js")
}

fn request_health_warning_core_script(suppressed: bool) -> String {
    let suppressed = if suppressed { "true" } else { "false" };
    include_str!("resources/codex_desktop/request_health_warning.js")
        .replace("__CCSWITCH_REQUEST_HEALTH_SUPPRESSED__", suppressed)
}

pub(crate) fn manual_summary_request_prompt() -> String {
    [
        MANUAL_SUMMARY_REQUEST_MARKER,
        MANUAL_SUMMARY_REQUEST_INSTRUCTION,
        "Create a faithful handoff summary of this coding session for a fresh session.",
        "Do not call tools, inspect files, change files, or continue implementation; summarize only the conversation already present.",
        "Return plain text with these headings on separate lines: Goal; Decisions and rationale; Changed files or areas; Current state; Failures and unresolved issues; Tests and verification; Not tested; Exact next action.",
        "Never claim a test ran unless the conversation records its result, and preserve recorded failures and user constraints.",
    ]
    .join(" ")
}

///
/// The fresh refork discovers app-server clients from the same patched client
/// registry used by routing compatibility. This core only owns the handoff
/// workflow and never touches rollout files or the proxy request history.
fn summary_handoff_core_script() -> String {
    let prompt = serde_json::to_string(&manual_summary_request_prompt())
        .expect("serialize manual summary request prompt");
    include_str!("resources/codex_desktop/summary_handoff.js")
        .replace("__CCSWITCH_MANUAL_SUMMARY_PROMPT__", &prompt)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexSummarizeRestartResult {
    pub new_thread_id: String,
    pub handoff_turn_id: String,
    pub debug_port: u16,
    pub target_id: String,
}

/// Coordinate the renderer-owned summary and fresh-root handoff without
/// duplicating app-server or rollout persistence logic in Rust.
pub(crate) async fn summarize_and_restart_codex_session(
    thread_id: &str,
) -> Result<CodexSummarizeRestartResult, String> {
    if thread_id.trim().is_empty() {
        return Err("A Codex thread id is required".to_string());
    }
    let thread_id_json =
        serde_json::to_string(thread_id).map_err(|error| format!("Invalid thread id: {error}"))?;
    let start_script = format!(
        r#"(() => {{
          const state = window[{patch_key:?}];
          if (!state || typeof state.startSummarizeSession !== 'function') return {{started:false, reason:'Codex compatibility layer is not ready'}};
          try {{ return state.startSummarizeSession({thread_id_json}); }} catch (error) {{ return {{started:false, reason:String(error?.message || error)}}; }}
        }})()"#,
        patch_key = MODEL_PICKER_PATCH_KEY,
    );
    let mut diagnostics = Vec::new();
    for (port, targets) in discover_codex_page_targets().await.pages_by_port {
        for target in targets {
            let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
                continue;
            };
            let started = match evaluate_cdp_expression(websocket_url, &start_script).await {
                Ok(value) => value
                    .pointer("/result/result/value")
                    .cloned()
                    .unwrap_or(Value::Null),
                Err(error) => {
                    diagnostics.push(format!("target {}: {error}", target.id));
                    continue;
                }
            };
            let job_id = started
                .get("jobId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if !started
                .get("started")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || job_id.is_empty()
            {
                diagnostics.push(format!(
                    "target {}: {}",
                    target.id,
                    started
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex Desktop did not start manual summarization")
                ));
                continue;
            }
            let job_id_json = serde_json::to_string(&job_id)
                .map_err(|error| format!("Invalid summary job id: {error}"))?;
            let poll_script = format!(
                r#"(() => {{
                  const state = window[{patch_key:?}];
                  return state && typeof state.readSummarizeJob === 'function' ? state.readSummarizeJob({job_id_json}) : null;
                }})()"#,
                patch_key = MODEL_PICKER_PATCH_KEY,
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(130);
            let summary = loop {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!(
                        "target {}: timed out waiting for Codex summary",
                        target.id
                    ));
                }
                tokio::time::sleep(Duration::from_millis(750)).await;
                let value = evaluate_cdp_expression(websocket_url, &poll_script).await?;
                let value = value
                    .pointer("/result/result/value")
                    .cloned()
                    .unwrap_or(Value::Null);
                match value.get("status").and_then(Value::as_str) {
                    Some("completed") => {
                        break value
                            .get("summary")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_default()
                            .to_string();
                    }
                    Some("failed") => {
                        return Err(value
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("Codex Desktop summary failed")
                            .to_string())
                    }
                    _ => {}
                }
            };
            if summary.is_empty() {
                return Err(format!(
                    "target {}: summary completed without text",
                    target.id
                ));
            }
            let summary_json = serde_json::to_string(&summary)
                .map_err(|error| format!("Invalid handoff summary: {error}"))?;
            let fresh_script = format!(
                r#"(() => {{
                  const state = window[{patch_key:?}];
                  if (!state || typeof state.startFreshSessionFromSummary !== 'function') return {{started:false, reason:'Fresh-session bridge is not ready'}};
                  try {{ return state.startFreshSessionFromSummary({thread_id_json}, {summary_json}); }} catch (error) {{ return {{started:false, reason:String(error?.message || error)}}; }}
                }})()"#,
                patch_key = MODEL_PICKER_PATCH_KEY,
            );
            let fresh = evaluate_cdp_expression(websocket_url, &fresh_script).await?;
            let fresh = fresh
                .pointer("/result/result/value")
                .cloned()
                .unwrap_or(Value::Null);
            let fresh_job_id = fresh
                .get("jobId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !fresh
                .get("started")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || fresh_job_id.is_empty()
            {
                return Err(fresh
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex did not start the fresh-session handoff")
                    .to_string());
            }
            let fresh_job_json = serde_json::to_string(fresh_job_id)
                .map_err(|error| format!("Invalid fresh-session job id: {error}"))?;
            let fresh_poll_script = format!(
                r#"(() => {{
                  const state = window[{patch_key:?}];
                  return state && typeof state.readFreshSessionJob === 'function' ? state.readFreshSessionJob({fresh_job_json}) : null;
                }})()"#,
                patch_key = MODEL_PICKER_PATCH_KEY,
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(130);
            loop {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!(
                        "target {}: timed out waiting for fresh-session handoff",
                        target.id
                    ));
                }
                tokio::time::sleep(Duration::from_millis(750)).await;
                let value = evaluate_cdp_expression(websocket_url, &fresh_poll_script).await?;
                let value = value
                    .pointer("/result/result/value")
                    .cloned()
                    .unwrap_or(Value::Null);
                match value.get("status").and_then(Value::as_str) {
                    Some("completed") => {
                        let new_thread_id = value
                            .get("newThreadId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let handoff_turn_id = value
                            .get("turnId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if new_thread_id.is_empty() || handoff_turn_id.is_empty() {
                            return Err(
                                "Fresh-session handoff completed without thread and turn ids"
                                    .to_string(),
                            );
                        }
                        return Ok(CodexSummarizeRestartResult {
                            new_thread_id,
                            handoff_turn_id,
                            debug_port: port,
                            target_id: target.id,
                        });
                    }
                    Some("failed") => {
                        return Err(value
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("Fresh-session handoff failed")
                            .to_string())
                    }
                    _ => {}
                }
            }
        }
    }
    Err(if diagnostics.is_empty() {
        "No Codex Desktop CDP target was found".to_string()
    } else {
        diagnostics.join("; ")
    })
}

#[derive(Debug, Clone)]
pub(crate) struct CodexContinuationResult {
    pub submitted: bool,
    pub mutation_attempted: bool,
    pub usage_limit_deferred: bool,
    pub turn_id: Option<String>,
    pub debug_port: Option<u16>,
    pub target_id: Option<String>,
    pub message: String,
}

fn codex_continuation_core_script() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT
        .get_or_init(|| {
            include_str!("resources/codex_desktop/continuation.js").replace(
                "__CCSWITCH_TERMINAL_ERROR_POLICY__",
                crate::proxy::providers::codex_terminal::TERMINAL_ERROR_POLICY_JSON,
            )
        })
        .as_str()
}

fn codex_continuation_bridge_script(method: &str, arguments: &str) -> String {
    let runtime_fingerprint = codex_renderer_runtime_fingerprint();
    format!(
        r#"(() => {{
          const state = window[{patch_key:?}];
          const operation = state && Object.getOwnPropertyDescriptor(state, {method:?})?.value;
          if (!state || state.rendererRuntimeFingerprint !== {runtime_fingerprint:?} || typeof operation !== 'function')
            return {{started:false, status:'unavailable', reason:'Codex compatibility layer is not ready'}};
          return operation.call(state, {arguments});
        }})()"#,
        patch_key = MODEL_PICKER_PATCH_KEY,
    )
}

const NATIVE_USAGE_LIMIT_COLLECT_METHOD: &str = "collectCodexNativeUsageLimitCandidates";

#[derive(Debug, Default, PartialEq)]
pub(crate) struct NativeUsageLimitSnapshot {
    pub(crate) candidates: Vec<ObservedUsageLimitTurn>,
    pub(crate) main_chat_proxy_turns: Vec<ObservedUsageLimitTurn>,
    pub(crate) unready_turns: Vec<UnreadyUsageLimitTurn>,
    pub(crate) conflicting_thread_ids: Vec<String>,
    pub(crate) stale_proxy_turns: Vec<ProxyUsageLimitTurn>,
    pub(crate) blocked_proxy_turns: Vec<ProxyUsageLimitTurn>,
    pub(crate) completed_proxy_turns: Vec<ProxyUsageLimitTurn>,
    pub(crate) unlisted_proxy_turns: Vec<ProxyUsageLimitTurn>,
    pub(crate) complete: bool,
    pub(crate) scan_in_progress: bool,
}

fn codex_native_usage_limit_collect_script(
    proxy_turns_json: &str,
    scan_id: Option<Uuid>,
) -> String {
    let scan_id = scan_id.map_or_else(|| "null".to_owned(), |id| format!("\"{id}\""));
    codex_continuation_bridge_script(
        NATIVE_USAGE_LIMIT_COLLECT_METHOD,
        &format!("{proxy_turns_json}, {scan_id}"),
    )
}

fn codex_native_recovery_install_script() -> &'static str {
    static SCRIPT: OnceLock<String> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let payload = serde_json::to_string(&CodexModelCatalogProjection::empty())
            .expect("serialize empty renderer catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let runtime = assemble_codex_renderer_runtime_script(
            &payload,
            false,
            true,
            true,
            runtime_fingerprint,
        );
        guarded_codex_native_recovery_install_script(runtime_fingerprint, &runtime)
    })
}

fn guarded_codex_native_recovery_install_script(fingerprint: &str, runtime: &str) -> String {
    format!(
        r#"(() => {{
          const state = window[{MODEL_PICKER_PATCH_KEY:?}];
          const operation = state && Object.getOwnPropertyDescriptor(state, {NATIVE_USAGE_LIMIT_COLLECT_METHOD:?})?.value;
          if (state?.rendererRuntimeFingerprint === {fingerprint:?} &&
              (typeof operation === 'function' || state.runPromise)) return;
          return {runtime};
        }})()"#,
    )
}

/// Collect active-to-failed observations from a guardian-verified renderer.
/// A missing or stale bridge is installed in place, then sampled once more
/// within this guardian query after the renderer discovers its local client.
pub(crate) async fn collect_native_usage_limit_candidates(
    websocket_url: &str,
    proxy_turns_json: &str,
    scan_id: Option<Uuid>,
    authorize: &(impl Fn(bool) -> bool + Sync),
) -> Option<NativeUsageLimitSnapshot> {
    let script = codex_native_usage_limit_collect_script(proxy_turns_json, scan_id);
    let evaluation = evaluate_cdp_expression_with_options(websocket_url, &script, true, authorize)
        .await
        .ok()
        .flatten()?;
    if evaluation
        .pointer("/result/result/value/status")
        .and_then(Value::as_str)
        == Some("unavailable")
    {
        let _ = evaluate_cdp_expression_if_authorized(
            websocket_url,
            codex_native_recovery_install_script(),
            authorize,
        )
        .await;
        let evaluation =
            evaluate_cdp_expression_with_options(websocket_url, &script, true, authorize)
                .await
                .ok()
                .flatten()?;
        return native_usage_limit_candidates_from_evaluation(&evaluation);
    }
    native_usage_limit_candidates_from_evaluation(&evaluation)
}

fn native_usage_limit_candidates_from_evaluation(
    evaluation: &Value,
) -> Option<NativeUsageLimitSnapshot> {
    if evaluation.pointer("/result/exceptionDetails").is_some() {
        return None;
    }
    let snapshot = evaluation.pointer("/result/result/value")?;
    let complete = snapshot.get("complete").and_then(Value::as_bool)?;
    let values = snapshot.get("candidates").and_then(Value::as_array)?;
    let candidates: Vec<_> = values
        .iter()
        .filter_map(|value| ObservedUsageLimitTurn::deserialize(value).ok())
        .filter(ObservedUsageLimitTurn::is_valid)
        .collect();
    let mut main_chat_proxy_turns = Vec::new();
    let proxy_confirmations_valid = match snapshot.get("mainChatProxyTurns") {
        None => true,
        Some(Value::Array(turns)) => {
            main_chat_proxy_turns.extend(
                turns
                    .iter()
                    .filter_map(|value| ObservedUsageLimitTurn::deserialize(value).ok())
                    .filter(ObservedUsageLimitTurn::is_valid_main_chat_proxy_turn),
            );
            main_chat_proxy_turns.len() == turns.len()
        }
        Some(_) => false,
    };
    let mut conflicting_thread_ids = Vec::new();
    let mut unready_turns = Vec::new();
    let unready_turns_valid = match snapshot.get("unreadyTurns") {
        None => true,
        Some(Value::Array(turns)) => {
            unready_turns.extend(
                turns
                    .iter()
                    .filter_map(|value| UnreadyUsageLimitTurn::deserialize(value).ok())
                    .filter(UnreadyUsageLimitTurn::is_valid),
            );
            unready_turns.len() == turns.len()
        }
        Some(_) => false,
    };
    let conflicts_valid = match snapshot.get("conflictingThreadIds") {
        None => true,
        Some(Value::Array(ids)) => {
            conflicting_thread_ids.extend(
                ids.iter()
                    .filter_map(Value::as_str)
                    .filter(|id| valid_continuation_identifier(id))
                    .map(str::to_owned),
            );
            conflicting_thread_ids.len() == ids.len()
        }
        Some(_) => false,
    };
    let read_proxy_turns = |field: &str| match snapshot.get(field) {
        None => Some((Vec::new(), true)),
        Some(Value::Array(rows)) => {
            let turns: Vec<_> = rows
                .iter()
                .filter_map(|value| ProxyUsageLimitTurn::deserialize(value).ok())
                .filter(ProxyUsageLimitTurn::is_valid)
                .collect();
            let valid = turns.len() == rows.len();
            Some((turns, valid))
        }
        Some(_) => None,
    };
    let (stale_proxy_turns, stale_proxy_turns_valid) = read_proxy_turns("staleProxyTurns")?;
    let (blocked_proxy_turns, blocked_proxy_turns_valid) = read_proxy_turns("blockedProxyTurns")?;
    let (completed_proxy_turns, completed_proxy_turns_valid) =
        read_proxy_turns("completedProxyTurns")?;
    let (unlisted_proxy_turns, unlisted_proxy_turns_valid) =
        read_proxy_turns("unlistedProxyTurns")?;
    let projection_valid = candidates.len() == values.len()
        && conflicts_valid
        && stale_proxy_turns_valid
        && blocked_proxy_turns_valid
        && completed_proxy_turns_valid
        && unlisted_proxy_turns_valid
        && proxy_confirmations_valid
        && unready_turns_valid;
    Some(NativeUsageLimitSnapshot {
        complete: complete && projection_valid,
        scan_in_progress: !complete
            && projection_valid
            && snapshot.get("scanInProgress").and_then(Value::as_bool) == Some(true),
        candidates,
        main_chat_proxy_turns,
        unready_turns,
        conflicting_thread_ids,
        stale_proxy_turns,
        blocked_proxy_turns,
        completed_proxy_turns,
        unlisted_proxy_turns,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexRibbonEvidence {
    NativeUsageLimit,
    ProxyWithNativeModel,
    ProxyWithRequestModel,
}

#[derive(Clone, Copy)]
enum CodexContinuationIntent<'a> {
    Aggressive {
        expected_turn_id: Option<&'a str>,
    },
    UsageLimit {
        expected_turn_id: &'a str,
        evidence: CodexRibbonEvidence,
    },
}

/// Submit a literal `continue` to the exact failed Codex thread through the
/// renderer-owned app-server client. Recovery never changes a visible draft or
/// uses the currently selected model/provider. A renderer job and a persisted
/// failed-turn marker prevent retries after an ambiguous mutation response.
pub(crate) async fn submit_codex_continuation(
    thread_id: &str,
    recovery_id: &str,
    expected_model: &str,
    observed_at_ms: i64,
    expected_turn_id: Option<&str>,
    authorize: impl Fn(bool) -> bool + Send + Sync,
) -> Result<CodexContinuationResult, String> {
    submit_codex_continuation_with_intent(
        thread_id,
        recovery_id,
        Some(expected_model),
        observed_at_ms,
        CodexContinuationIntent::Aggressive { expected_turn_id },
        authorize,
    )
    .await
}

pub(crate) async fn submit_codex_usage_limit_continuation(
    thread_id: &str,
    recovery_id: &str,
    expected_model: Option<&str>,
    observed_at_ms: i64,
    expected_turn_id: &str,
    evidence: CodexRibbonEvidence,
    authorize: impl Fn(bool) -> bool + Send + Sync,
) -> Result<CodexContinuationResult, String> {
    if expected_turn_id.trim().is_empty() {
        return Err("The usage-limited Codex turn is required".to_string());
    }
    submit_codex_continuation_with_intent(
        thread_id,
        recovery_id,
        expected_model,
        observed_at_ms,
        CodexContinuationIntent::UsageLimit {
            expected_turn_id,
            evidence,
        },
        authorize,
    )
    .await
}

fn codex_continuation_start_script(
    thread_id: &str,
    recovery_id: &str,
    expected_model: Option<&str>,
    observed_at_ms: i64,
    intent: CodexContinuationIntent<'_>,
) -> Result<(String, String), String> {
    if thread_id.trim().is_empty() || recovery_id.trim().is_empty() {
        return Err("An exact Codex thread and recovery id are required".to_string());
    }
    let allows_missing_model = matches!(
        intent,
        CodexContinuationIntent::UsageLimit {
            evidence: CodexRibbonEvidence::NativeUsageLimit,
            ..
        }
    );
    let expected_model = match expected_model.map(str::trim) {
        Some(model) if !model.is_empty() && !model.eq_ignore_ascii_case("unknown") => Some(model),
        None if allows_missing_model => None,
        _ => return Err("The interrupted Codex model is required".to_string()),
    };
    if observed_at_ms <= 0 {
        return Err("The interrupted turn observation time is required".to_string());
    }
    let thread_id_json =
        serde_json::to_string(thread_id.trim()).map_err(|error| error.to_string())?;
    let recovery_id_json =
        serde_json::to_string(recovery_id.trim()).map_err(|error| error.to_string())?;
    let expected_model_json =
        serde_json::to_string(&expected_model).map_err(|error| error.to_string())?;
    let arguments =
        format!("{thread_id_json}, {recovery_id_json}, {expected_model_json}, {observed_at_ms}");
    let start_script = match intent {
        CodexContinuationIntent::UsageLimit {
            expected_turn_id,
            evidence,
        } => {
            if !valid_continuation_identifier(expected_turn_id) {
                return Err("An exact interrupted Codex turn id is required".to_string());
            }
            let (require_native_observation, allow_missing_proxy_model) = match evidence {
                CodexRibbonEvidence::NativeUsageLimit => (true, false),
                CodexRibbonEvidence::ProxyWithNativeModel => (false, false),
                CodexRibbonEvidence::ProxyWithRequestModel => {
                    if expected_model
                        .and_then(proxy_recovery_request_model)
                        .is_none()
                    {
                        return Err("The interrupted Codex request model is required".to_string());
                    }
                    (false, true)
                }
            };
            let turn_id_json =
                serde_json::to_string(expected_turn_id).map_err(|error| error.to_string())?;
            codex_continuation_bridge_script(
                "startCodexUsageLimitContinuation",
                &format!("{arguments}, {turn_id_json}, {require_native_observation}, {allow_missing_proxy_model}"),
            )
        }
        CodexContinuationIntent::Aggressive { expected_turn_id } => {
            let arguments = match expected_turn_id {
                None => arguments,
                Some(turn_id) if valid_continuation_identifier(turn_id) => {
                    let turn_id_json =
                        serde_json::to_string(turn_id).map_err(|error| error.to_string())?;
                    format!("{arguments}, {turn_id_json}")
                }
                Some(_) => return Err("An exact interrupted Codex turn id is required".to_string()),
            };
            codex_continuation_bridge_script("startCodexContinuation", &arguments)
        }
    };
    Ok((start_script, recovery_id_json))
}

async fn submit_codex_continuation_with_intent(
    thread_id: &str,
    recovery_id: &str,
    expected_model: Option<&str>,
    observed_at_ms: i64,
    intent: CodexContinuationIntent<'_>,
    authorize: impl Fn(bool) -> bool + Send + Sync,
) -> Result<CodexContinuationResult, String> {
    let (start_script, recovery_id_json) = codex_continuation_start_script(
        thread_id,
        recovery_id,
        expected_model,
        observed_at_ms,
        intent,
    )?;
    let mut diagnostics = Vec::new();
    for (port, targets) in discover_codex_page_targets().await.pages_by_port {
        if let Some(result) = submit_codex_continuation_to_targets(
            targets,
            port,
            &start_script,
            &recovery_id_json,
            &authorize,
            &mut diagnostics,
        )
        .await?
        {
            return Ok(result);
        }
    }
    Err(if diagnostics.is_empty() {
        "No Codex Desktop CDP target was found".to_string()
    } else {
        diagnostics.join("; ")
    })
}

async fn abandon_codex_continuation_preparation(
    target: &CdpTarget,
    port: u16,
    cancel_script: &str,
    diagnostic: String,
    diagnostics: &mut Vec<String>,
) -> Option<CodexContinuationResult> {
    diagnostics.push(diagnostic);
    let websocket_url = target.web_socket_debugger_url.as_deref()?;
    // Preparation never sends turn/start. Retire its exact job if reachable,
    // but do not let an unreachable target consume the next target's budget.
    let evaluation = tokio::time::timeout(
        Duration::from_secs(1),
        evaluate_cdp_expression(websocket_url, cancel_script),
    )
    .await
    .ok()?
    .ok()?;
    let value = evaluation.pointer("/result/result/value")?;
    if value.get("cancelled").and_then(Value::as_bool) == Some(false)
        || value.get("mutationAttempted").and_then(Value::as_bool) == Some(true)
        || value.get("submitted").and_then(Value::as_bool) == Some(true)
    {
        return Some(CodexContinuationResult {
            submitted: value.get("submitted").and_then(Value::as_bool) == Some(true),
            mutation_attempted: true,
            usage_limit_deferred: false,
            turn_id: None,
            debug_port: Some(port),
            target_id: Some(target.id.clone()),
            message: "A continuation was already attempted; its result is uncertain".to_string(),
        });
    }
    None
}

/// Recover an explicit result after a post-authorization CDP acknowledgement
/// is lost. This reads the same renderer job through the same target only. It
/// never invokes commit again or advances to another renderer.
async fn reconcile_committed_continuation_job(
    websocket_url: &str,
    poll_script: &str,
    deadline: tokio::time::Instant,
    port: u16,
    target_id: &str,
) -> Option<CodexContinuationResult> {
    loop {
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let evaluation = match tokio::time::timeout_at(
            deadline,
            evaluate_cdp_expression(websocket_url, poll_script),
        )
        .await
        {
            Ok(Ok(value)) => value,
            Ok(Err(_)) | Err(_) => {
                tokio::time::sleep_until(
                    (tokio::time::Instant::now() + Duration::from_millis(100)).min(deadline),
                )
                .await;
                continue;
            }
        };
        if evaluation.pointer("/result/exceptionDetails").is_some() {
            tokio::time::sleep_until(
                (tokio::time::Instant::now() + Duration::from_millis(100)).min(deadline),
            )
            .await;
            continue;
        }
        let value = evaluation
            .pointer("/result/result/value")
            .cloned()
            .unwrap_or(Value::Null);
        let status = value.get("status").and_then(Value::as_str);
        let submitted = value.get("submitted").and_then(Value::as_bool);
        let mutation_attempted = value.get("mutationAttempted").and_then(Value::as_bool);
        if status == Some("completed")
            && submitted == Some(true)
            && mutation_attempted == Some(true)
        {
            let Some(turn_id) = value
                .get("turnId")
                .and_then(Value::as_str)
                .filter(|turn_id| !turn_id.trim().is_empty())
            else {
                continue;
            };
            return Some(CodexContinuationResult {
                submitted: true,
                mutation_attempted: true,
                usage_limit_deferred: false,
                turn_id: Some(turn_id.to_owned()),
                debug_port: Some(port),
                target_id: Some(target_id.to_owned()),
                message: value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Continuation submitted to the interrupted Codex thread")
                    .to_string(),
            });
        }
        if status == Some("completed")
            && submitted == Some(false)
            && mutation_attempted == Some(false)
        {
            return Some(CodexContinuationResult {
                submitted: false,
                mutation_attempted: false,
                usage_limit_deferred: value
                    .get("usageLimitDeferred")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                turn_id: None,
                debug_port: Some(port),
                target_id: Some(target_id.to_owned()),
                message: value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex continuation was not submitted")
                    .to_string(),
            });
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(100)).min(deadline),
        )
        .await;
    }
}

async fn submit_codex_continuation_to_targets(
    targets: Vec<CdpTarget>,
    port: u16,
    start_script: &str,
    recovery_id_json: &str,
    authorize: &(impl Fn(bool) -> bool + Sync),
    diagnostics: &mut Vec<String>,
) -> Result<Option<CodexContinuationResult>, String> {
    let poll_script =
        codex_continuation_bridge_script("readCodexContinuationJob", recovery_id_json);
    let confirm_script =
        codex_continuation_bridge_script("confirmCodexContinuation", recovery_id_json);
    let commit_script =
        codex_continuation_bridge_script("commitCodexContinuation", recovery_id_json);
    let cancel_script =
        codex_continuation_bridge_script("cancelCodexContinuation", recovery_id_json);
    'targets: for target in targets {
        let Some(websocket_url) = target.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let pending_diagnostic = || {
            format!(
                "target {}: continuation is still pending; no second submission was attempted",
                target.id
            )
        };
        let diagnostic = 'preparation: {
            // Only these read-only operations can abandon this renderer.
            let evaluation = match evaluate_cdp_expression(websocket_url, start_script).await {
                Ok(value) => value,
                Err(error) => break 'preparation format!("target {}: {error}", target.id),
            };
            if let Some(exception) = evaluation.pointer("/result/exceptionDetails") {
                break 'preparation format!(
                    "target {}: CDP evaluation failed: {exception}",
                    target.id
                );
            }
            let started = evaluation
                .pointer("/result/result/value")
                .cloned()
                .unwrap_or(Value::Null);
            if started.get("started").and_then(Value::as_bool) != Some(true) {
                // The guarded start did not invoke preparation.
                diagnostics.push(format!(
                    "target {}: {}",
                    target.id,
                    started
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("Continuation was not started")
                ));
                continue 'targets;
            }
            let preparation_deadline =
                tokio::time::Instant::now() + CODEX_CONTINUATION_PREPARATION_TIMEOUT;
            let mut deadline = preparation_deadline;
            let mut confirmation_requested = false;
            let mut commit_requested = false;
            while tokio::time::Instant::now() < deadline {
                let evaluation = match tokio::time::timeout_at(
                    deadline,
                    evaluate_cdp_expression(websocket_url, &poll_script),
                )
                .await
                {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(format!("target {}: {error}", target.id)),
                    Err(_) => Err(pending_diagnostic()),
                };
                if tokio::time::Instant::now() >= deadline {
                    if commit_requested {
                        return Err(pending_diagnostic());
                    }
                    break 'preparation pending_diagnostic();
                }
                let evaluation = match evaluation {
                    Ok(value) => value,
                    Err(diagnostic) if commit_requested => {
                        if let Some(result) = reconcile_committed_continuation_job(
                            websocket_url,
                            &poll_script,
                            deadline,
                            port,
                            &target.id,
                        )
                        .await
                        {
                            return Ok(Some(result));
                        }
                        return Err(diagnostic);
                    }
                    Err(diagnostic) => break 'preparation diagnostic,
                };
                if let Some(exception) = evaluation.pointer("/result/exceptionDetails") {
                    let diagnostic =
                        format!("target {}: CDP evaluation failed: {exception}", target.id);
                    if commit_requested {
                        if let Some(result) = reconcile_committed_continuation_job(
                            websocket_url,
                            &poll_script,
                            deadline,
                            port,
                            &target.id,
                        )
                        .await
                        {
                            return Ok(Some(result));
                        }
                        return Err(diagnostic);
                    }
                    break 'preparation diagnostic;
                }
                let value = evaluation
                    .pointer("/result/result/value")
                    .cloned()
                    .unwrap_or(Value::Null);
                let status = value.get("status").and_then(Value::as_str);
                let is_ribbon_resume =
                    value.get("intent").and_then(Value::as_str) == Some("UsageLimitResume");
                let submitted = value.get("submitted").and_then(Value::as_bool) == Some(true);
                let attempted =
                    value.get("mutationAttempted").and_then(Value::as_bool) == Some(true);
                let turn_id = value
                    .get("turnId")
                    .and_then(Value::as_str)
                    .filter(|turn_id| !turn_id.trim().is_empty())
                    .map(str::to_owned);
                let completed_submission =
                    status == Some("completed") && submitted && attempted && turn_id.is_some();
                // start can reattach to a previous job. Its mutation evidence
                // takes precedence over this invocation's local commit flag.
                if (commit_requested && completed_submission)
                    || (!commit_requested
                        && (submitted || attempted || status == Some("submitting")))
                    || (status == Some("completed") && attempted)
                {
                    let result_submitted = if commit_requested {
                        completed_submission
                    } else {
                        submitted
                    };
                    return Ok(Some(CodexContinuationResult {
                        submitted: result_submitted,
                        mutation_attempted: true,
                        usage_limit_deferred: false,
                        turn_id: turn_id.filter(|_| result_submitted),
                        debug_port: Some(port),
                        target_id: Some(target.id),
                        message: value
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or(
                                "A continuation was already attempted; its result is uncertain",
                            )
                            .to_string(),
                    }));
                }
                match status {
                    Some("completed") => {
                        if commit_requested
                            && (value.get("submitted").and_then(Value::as_bool) != Some(false)
                                || value.get("mutationAttempted").and_then(Value::as_bool)
                                    != Some(false))
                        {
                            return Err(format!("target {}: CDP continuation commit failed: completion acknowledgement is incomplete; result is uncertain", target.id));
                        }
                        let reason = value
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("Codex did not confirm the targeted continuation");
                        let usage_limit_read_unavailable = is_ribbon_resume
                            && value
                                .get("usageLimitReadUnavailable")
                                .and_then(Value::as_bool)
                                == Some(true)
                            && value.get("usageLimitDeferred").and_then(Value::as_bool)
                                == Some(true);
                        if !commit_requested
                            && value.get("submitted").and_then(Value::as_bool) == Some(false)
                            && value.get("mutationAttempted").and_then(Value::as_bool)
                                == Some(false)
                            && (usage_limit_read_unavailable
                                || reason.starts_with("Codex Desktop request client was not found"))
                        {
                            break 'preparation format!("target {}: {reason}", target.id);
                        }
                        // Semantic stops are authoritative, including user
                        // actions, terminal errors and changed thread bindings.
                        return Ok(Some(CodexContinuationResult {
                            submitted: false,
                            mutation_attempted: false,
                            usage_limit_deferred: value
                                .get("usageLimitDeferred")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            turn_id: None,
                            debug_port: Some(port),
                            target_id: Some(target.id),
                            message: reason.to_string(),
                        }));
                    }
                    Some("prepared") if !confirmation_requested && !commit_requested => {
                        // Final renderer reads are preparation only. Complete
                        // them before native policy and budget authorization;
                        // the confirmed sender has no await before turn/start.
                        confirmation_requested = true;
                        let confirmed = match tokio::time::timeout_at(
                            preparation_deadline,
                            evaluate_cdp_expression(websocket_url, &confirm_script),
                        )
                        .await
                        {
                            Ok(Ok(value)) => value,
                            Ok(Err(error)) => {
                                break 'preparation format!("target {}: {error}", target.id)
                            }
                            Err(_) => break 'preparation pending_diagnostic(),
                        };
                        if let Some(exception) = confirmed.pointer("/result/exceptionDetails") {
                            break 'preparation format!(
                                "target {}: CDP confirmation failed: {exception}",
                                target.id
                            );
                        }
                        if confirmed
                            .pointer("/result/result/value/started")
                            .and_then(Value::as_bool)
                            != Some(true)
                        {
                            let reason = confirmed
                                .pointer("/result/result/value/reason")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex continuation confirmation was not started");
                            break 'preparation format!("target {}: {reason}", target.id);
                        }
                    }
                    Some("confirmed") if confirmation_requested && !commit_requested => {
                        // Only this invocation's completed confirmation can
                        // authorize its send; never reuse an older final read.
                        let session = if authorize(false) {
                            match tokio::time::timeout_at(
                                preparation_deadline,
                                connect_cdp_runtime(websocket_url),
                            )
                            .await
                            {
                                Ok(Ok(session)) => Some(session),
                                Ok(Err(error)) => {
                                    break 'preparation format!("target {}: {error}", target.id)
                                }
                                Err(_) => break 'preparation pending_diagnostic(),
                            }
                        } else {
                            None
                        };
                        if tokio::time::Instant::now() >= preparation_deadline {
                            break 'preparation pending_diagnostic();
                        }
                        // Final authorization follows Runtime.enable so a
                        // socket opened during a policy change cannot send.
                        let Some(mut session) = session.filter(|_| authorize(true)) else {
                            if let Some(result) = abandon_codex_continuation_preparation(
                                &target,
                                port,
                                &cancel_script,
                                format!(
                                    "target {}: Continuation authorization was revoked",
                                    target.id
                                ),
                                diagnostics,
                            )
                            .await
                            {
                                return Ok(Some(result));
                            }
                            return Ok(Some(CodexContinuationResult {
                                submitted: false,
                                mutation_attempted: false,
                                // Authorization can be revoked by a scan during
                                // preparation. A fresh binding can be tried again.
                                usage_limit_deferred: true,
                                turn_id: None,
                                debug_port: Some(port),
                                target_id: Some(target.id),
                                message: "Continuation authorization was revoked".to_string(),
                            }));
                        };
                        // The recovery journal now owns the mutation. Keep
                        // polling this renderer within a fresh deadline.
                        commit_requested = true;
                        deadline = tokio::time::Instant::now() + CODEX_CONTINUATION_ACK_TIMEOUT;
                        let committed = match tokio::time::timeout_at(
                            deadline,
                            session.evaluate(&commit_script, false),
                        )
                        .await
                        {
                            Ok(Ok(value)) => value,
                            Ok(Err(error)) => {
                                if let Some(result) = reconcile_committed_continuation_job(
                                    websocket_url,
                                    &poll_script,
                                    deadline,
                                    port,
                                    &target.id,
                                )
                                .await
                                {
                                    return Ok(Some(result));
                                }
                                return Err(format!("target {}: {error}", target.id));
                            }
                            Err(_) => return Err(pending_diagnostic()),
                        };
                        if let Some(exception) = committed.pointer("/result/exceptionDetails") {
                            let diagnostic = format!(
                                "target {}: CDP continuation commit failed: {exception}",
                                target.id
                            );
                            if let Some(result) = reconcile_committed_continuation_job(
                                websocket_url,
                                &poll_script,
                                deadline,
                                port,
                                &target.id,
                            )
                            .await
                            {
                                return Ok(Some(result));
                            }
                            return Err(diagnostic);
                        }
                        let started = committed
                            .pointer("/result/result/value/started")
                            .and_then(Value::as_bool);
                        if started.is_none() {
                            let diagnostic = format!("target {}: CDP continuation commit failed: acknowledgement is incomplete; result is uncertain", target.id);
                            if let Some(result) = reconcile_committed_continuation_job(
                                websocket_url,
                                &poll_script,
                                deadline,
                                port,
                                &target.id,
                            )
                            .await
                            {
                                return Ok(Some(result));
                            }
                            return Err(diagnostic);
                        }
                        if started == Some(false) {
                            // A positive no-mutation acknowledgement for a lost
                            // preparation must not retire this still-failed turn.
                            let missing_preparation = committed
                                .pointer("/result/result/value/status")
                                .and_then(Value::as_str)
                                == Some("missingPreparation")
                                && committed
                                    .pointer("/result/result/value/mutationAttempted")
                                    .and_then(Value::as_bool)
                                    == Some(false);
                            return Ok(Some(CodexContinuationResult {
                                submitted: false,
                                mutation_attempted: false,
                                usage_limit_deferred: is_ribbon_resume && missing_preparation,
                                turn_id: None,
                                debug_port: Some(port),
                                target_id: Some(target.id),
                                message: committed
                                    .pointer("/result/result/value/reason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Codex continuation commit was not started")
                                    .to_string(),
                            }));
                        }
                    }
                    Some("pending") | Some("submitting") if commit_requested => {}
                    Some("pending") | Some("confirming") if !commit_requested => {}
                    Some("unavailable") if commit_requested => {
                        return Err(format!("target {}: Codex compatibility runtime was replaced after continuation commit; result is uncertain", target.id));
                    }
                    _ => {
                        let diagnostic = format!("target {}: Codex compatibility layer is not ready: continuation preparation job was not found", target.id);
                        if commit_requested {
                            if let Some(result) = reconcile_committed_continuation_job(
                                websocket_url,
                                &poll_script,
                                deadline,
                                port,
                                &target.id,
                            )
                            .await
                            {
                                return Ok(Some(result));
                            }
                            return Err(diagnostic);
                        }
                        break 'preparation diagnostic;
                    }
                }
                tokio::time::sleep_until(
                    (tokio::time::Instant::now() + Duration::from_millis(250)).min(deadline),
                )
                .await;
            }
            if commit_requested {
                return Err(pending_diagnostic());
            }
            pending_diagnostic()
        };
        if let Some(result) = abandon_codex_continuation_preparation(
            &target,
            port,
            &cancel_script,
            diagnostic,
            diagnostics,
        )
        .await
        {
            return Ok(Some(result));
        }
    }
    Ok(None)
}

/// 构造 renderer 注入脚本：触发新版本地历史目录同步，并修复模型白名单和缓存。
#[cfg(test)]
fn build_model_picker_unlock_script(catalog: &CodexModelCatalogProjection) -> String {
    build_model_picker_unlock_script_with_state(catalog, false)
}

/// Assemble the exact renderer program that is injected through CDP.
///
/// The same assembly path is used for the runtime fingerprint and for the
/// live payload. Keeping these paths together means slot wiring and fragment
/// ordering changes invalidate the installed renderer automatically; they do
/// not require another hand-maintained scheduler number.
fn assemble_codex_renderer_runtime_script(
    catalog_payload: &str,
    catalog_released: bool,
    request_health_warning_suppressed: bool,
    recovery_only: bool,
    runtime_fingerprint: &str,
) -> String {
    let catalog_payload_selection_core = catalog_payload_selection_core_script();
    let app_server_model_list_scope_core = app_server_model_list_scope_core_script();
    let model_patch_core = model_picker_patch_core_script();
    let native_boolean_reasoning_core =
        include_str!("resources/codex_desktop/native_boolean_reasoning.js");
    let query_cache_lifecycle_core =
        include_str!("resources/codex_desktop/model_picker_cache_lifecycle.js");
    let model_picker_release_core = include_str!("resources/codex_desktop/model_picker_release.js");
    let model_picker_diagnostics_core =
        include_str!("resources/codex_desktop/model_picker_diagnostics.js");
    let guardian_v2_patch_core = guardian_v2_compatibility_patch_core_script();
    let request_normalization_core = app_server_request_normalization_core_script();
    let history_lineage_hydration_core = history_lineage_hydration_core_script();
    let module_client_discovery_core = app_server_module_client_discovery_core_script();
    let webpack_discovery_core = include_str!("resources/codex_desktop/webpack_discovery.js");
    let native_reasoning_visibility_core =
        include_str!("resources/codex_desktop/native_reasoning_visibility.js");
    let request_health_warning_core =
        request_health_warning_core_script(request_health_warning_suppressed);
    let summary_handoff_core = summary_handoff_core_script();
    let codex_continuation_core = codex_continuation_core_script();
    let owner_remote_view_core = include_str!("resources/codex_desktop/owner_remote_view.js");
    let native_usage_limit_observer_core =
        include_str!("resources/codex_desktop/native_usage_limit_observer.js");

    // Resolve executable fragments before inserting opaque provider metadata.
    include_str!("resources/codex_desktop/renderer_runtime.js")
        .replace(
            "/*__CCSWITCH_CATALOG_PAYLOAD_SELECTION_CORE__*/",
            catalog_payload_selection_core,
        )
        .replace(
            "/*__CCSWITCH_MODEL_PICKER_RELEASE_CORE__*/",
            model_picker_release_core,
        )
        .replace(
            "/*__CCSWITCH_QUERY_CACHE_LIFECYCLE_CORE__*/",
            query_cache_lifecycle_core,
        )
        .replace("/*__CCSWITCH_MODEL_PATCH_CORE__*/", model_patch_core)
        .replace(
            "/*__CCSWITCH_NATIVE_BOOLEAN_REASONING_CORE__*/",
            native_boolean_reasoning_core,
        )
        .replace(
            "/*__CCSWITCH_GUARDIAN_V2_PATCH_CORE__*/",
            guardian_v2_patch_core,
        )
        .replace(
            "/*__CCSWITCH_REQUEST_NORMALIZATION_CORE__*/",
            request_normalization_core,
        )
        .replace(
            "/*__CCSWITCH_HISTORY_LINEAGE_HYDRATION_CORE__*/",
            history_lineage_hydration_core,
        )
        .replace(
            "/*__CCSWITCH_MODULE_CLIENT_DISCOVERY_CORE__*/",
            module_client_discovery_core,
        )
        .replace(
            "/*__CCSWITCH_WEBPACK_DISCOVERY_CORE__*/",
            webpack_discovery_core,
        )
        .replace(
            "/*__CCSWITCH_NATIVE_REASONING_VISIBILITY_CORE__*/",
            native_reasoning_visibility_core,
        )
        .replace(
            "/*__CCSWITCH_MODEL_PICKER_DIAGNOSTICS_CORE__*/",
            model_picker_diagnostics_core,
        )
        .replace(
            "/*__CCSWITCH_REQUEST_HEALTH_WARNING_CORE__*/",
            &request_health_warning_core,
        )
        .replace(
            "/*__CCSWITCH_SUMMARY_HANDOFF_CORE__*/",
            &summary_handoff_core,
        )
        .replace(
            "/*__CCSWITCH_CODEX_CONTINUATION_CORE__*/",
            codex_continuation_core,
        )
        .replace(
            "/*__CCSWITCH_OWNER_REMOTE_VIEW_CORE__*/",
            owner_remote_view_core,
        )
        .replace(
            "/*__CCSWITCH_NATIVE_USAGE_LIMIT_OBSERVER_CORE__*/",
            native_usage_limit_observer_core,
        )
        .replace(
            "/*__CCSWITCH_APP_SERVER_MODEL_LIST_SCOPE_CORE__*/",
            app_server_model_list_scope_core,
        )
        .replace(
            "__CCSWITCH_CATALOG_RELEASED__",
            if catalog_released { "true" } else { "false" },
        )
        .replace(
            "__CCSWITCH_RECOVERY_ONLY__",
            if recovery_only { "true" } else { "false" },
        )
        .replace(
            "__CCSWITCH_PATCH_KEY__",
            &serde_json::to_string(MODEL_PICKER_PATCH_KEY).expect("serialize renderer patch key"),
        )
        .replace(
            "__CCSWITCH_RENDERER_RUNTIME_FINGERPRINT__",
            &serde_json::to_string(runtime_fingerprint)
                .expect("serialize renderer runtime fingerprint"),
        )
        .replace("__CCSWITCH_CATALOG_PAYLOAD__", catalog_payload)
}

fn codex_renderer_runtime_template_for_fingerprint() -> String {
    // Keep a valid, deterministic payload in the template so the fingerprint
    // covers the final assembled program without including the live catalog.
    assemble_codex_renderer_runtime_script(
        r#"{"__ccswitch_catalog_slot__":true}"#,
        false,
        false,
        false,
        "__ccswitch_runtime_fingerprint_slot__",
    )
}

fn build_model_picker_unlock_script_with_state(
    catalog: &CodexModelCatalogProjection,
    catalog_released: bool,
) -> String {
    let payload = serde_json::to_string(catalog).unwrap_or_else(|_| "{}".to_string());
    let runtime_fingerprint = codex_renderer_runtime_fingerprint();
    let settings = crate::settings::get_settings();
    let request_health_warning_suppressed = CODEX_REQUEST_HEALTH_WARNINGS_SUPPRESSED
        .load(Ordering::Acquire)
        || !crate::settings::request_health_windows_notifications_active(&settings.request_health);
    assemble_codex_renderer_runtime_script(
        &payload,
        catalog_released,
        request_health_warning_suppressed,
        false,
        runtime_fingerprint,
    )
}

/// 启动 Codex Desktop，并传入 remote debugging 参数。
pub(crate) fn launch_codex_with_debug_port(
    executable: &Path,
    debug_port: u16,
) -> Result<(), String> {
    if let Some(running) = checked_running_codex_desktop()? {
        return Err(format!(
            "Codex Desktop is already running at {}. Check its current connection again.",
            running.display()
        ));
    }
    let launch_timezone =
        crate::codex_egress_timezone::resolve_launch_timezone(&crate::settings::get_settings());
    #[cfg(target_os = "macos")]
    {
        if launch_timezone.is_none() {
            if let Some(bundle) = macos_codex_bundle_for_executable(executable) {
                let mut command = Command::new("open");
                command.arg(bundle).arg("--args");
                append_codex_debug_args(&mut command, debug_port);
                return command
                    .spawn()
                    .map(|_| {
                        crate::codex_egress_timezone::mark_codex_timezone_applied();
                    })
                    .map_err(|error| {
                        format!("failed to launch {}: {error}", executable.display())
                    });
            }
        } else {
            log::warn!(
                "Codex egress timezone injection is not supported through macOS LaunchServices; launching the bundle executable directly"
            );
        }
    }
    let mut command = Command::new(executable);
    append_codex_debug_args(&mut command, debug_port);
    apply_codex_launch_timezone(&mut command, launch_timezone.as_deref());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        if let Some(aumid) = windows_launch::resolve_app_id(executable)? {
            return windows_launch::activate(&aumid, Some(debug_port));
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
        .spawn()
        .map(|_| {
            crate::codex_egress_timezone::mark_codex_timezone_applied();
        })
        .map_err(|error| format!("failed to launch {}: {error}", executable.display()))
}

fn apply_codex_launch_timezone(command: &mut Command, timezone: Option<&str>) {
    if let Some(timezone) = timezone {
        command.env("TZ", timezone);
    }
}

/// 为 Desktop 启动命令追加 Chromium remote-debugging 参数。
fn append_codex_debug_args(command: &mut Command, debug_port: u16) {
    command
        .arg(format!("--remote-debugging-port={debug_port}"))
        .arg(format!(
            "--remote-allow-origins=http://127.0.0.1:{debug_port}"
        ));
}

/// Windows 下查找 Codex App 主进程的脚本。
///
/// 新版 MSIX 将统一应用壳改名为 `ChatGPT.exe`，但只允许来自 `OpenAI.Codex`
/// 包目录的同名进程，避免误把独立 ChatGPT 应用接入 Codex 的 CDP 修复链路。
#[cfg(target_os = "windows")]
const DETECT_CODEX_MAIN_PROCESS_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Get-CimInstance Win32_Process -Filter "Name = 'Codex.exe' OR Name = 'ChatGPT.exe'" |
  Where-Object {
    if (-not $_.ExecutablePath -or $_.CommandLine -match ' --type=') { return $false }
    $leaf = Split-Path -Leaf $_.ExecutablePath
    $legacyCodex = $leaf -ceq 'Codex.exe'
    $unifiedCodex = $leaf -ceq 'ChatGPT.exe' -and $_.ExecutablePath -match '\\WindowsApps\\OpenAI\.Codex(?:\.Preview)?_'
    return $legacyCodex -or $unifiedCodex
  } |
  Select-Object -First 1 -ExpandProperty ExecutablePath
"#;

pub(crate) async fn detect_running_codex_desktop() -> Result<Option<PathBuf>, String> {
    run_codex_native_query(checked_running_codex_desktop)
        .await
        .ok_or_else(codex_process_query_failure)?
}

fn checked_running_codex_desktop() -> Result<Option<PathBuf>, String> {
    probe_running_codex_main_process().map_err(|()| codex_process_query_failure())
}

fn codex_process_query_failure() -> String {
    "CCSwitchMulti could not verify whether Codex Desktop is running. Check again to retry."
        .to_owned()
}

pub(crate) async fn detect_running_codex_main_process_for_guardian() -> Result<Option<PathBuf>, ()>
{
    run_codex_native_query(probe_running_codex_main_process)
        .await
        .ok_or(())?
}

pub(crate) fn detect_running_codex_main_process() -> Option<PathBuf> {
    probe_running_codex_main_process().ok().flatten()
}

fn probe_running_codex_main_process() -> Result<Option<PathBuf>, ()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let script = DETECT_CODEX_MAIN_PROCESS_SCRIPT;
        let mut command = crate::powershell::command();
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW);
        let output =
            command_output_with_timeout(&mut command, CODEX_NATIVE_QUERY_TIMEOUT).ok_or(())?;
        parse_windows_codex_main_process_output(output.status.success(), &output.stdout)
    }

    #[cfg(target_os = "macos")]
    {
        Ok(detect_running_macos_codex_main_process())
    }

    #[cfg(target_os = "linux")]
    {
        Ok(detect_running_linux_codex_main_process())
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Ok(None)
    }
}

#[cfg(any(target_os = "windows", test))]
fn parse_windows_codex_main_process_output(
    succeeded: bool,
    stdout: &[u8],
) -> Result<Option<PathBuf>, ()> {
    if !succeeded {
        return Err(());
    }
    let path = std::str::from_utf8(stdout).map_err(|_| ())?.trim();
    if path.contains(['\r', '\n', '\0']) {
        return Err(());
    }
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

/// List only verified Codex Desktop shells. CLI/app-server processes are
/// intentionally excluded because they can share the `Codex.exe` name.
#[cfg(target_os = "windows")]
pub(crate) fn list_running_codex_desktop_process_ids() -> Result<Vec<u32>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let script = r#"
Get-CimInstance Win32_Process -Filter "Name = 'Codex.exe' OR Name = 'ChatGPT.exe'" |
  Where-Object {
    if (-not $_.ExecutablePath -or $_.CommandLine -match ' --type=') { return $false }
    $leaf = Split-Path -Leaf $_.ExecutablePath
    $legacyCodex = $leaf -ceq 'Codex.exe'
    $unifiedCodex = $leaf -ceq 'ChatGPT.exe' -and $_.ExecutablePath -match '\\WindowsApps\\OpenAI\.Codex(?:\.Preview)?_'
    return $legacyCodex -or $unifiedCodex
  } |
  Select-Object -ExpandProperty ProcessId
"#;
    let output = crate::powershell::command()
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("failed to inspect Codex Desktop processes: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect())
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn list_running_codex_desktop_process_ids() -> Result<Vec<u32>, String> {
    Ok(Vec::new())
}

/// Stop only the verified Desktop shells captured immediately before the
/// switch. The wait prevents a new shell from racing the old WebView2 exit.
#[cfg(target_os = "windows")]
pub(crate) fn terminate_running_codex_desktop_processes(
    expected_ids: &[u32],
) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let running = list_running_codex_desktop_process_ids()?;
    let verified = expected_ids
        .iter()
        .copied()
        .filter(|pid| running.contains(pid))
        .collect::<Vec<_>>();
    for pid in &verified {
        let output = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|error| format!("failed to stop Codex Desktop PID {pid}: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "failed to stop Codex Desktop PID {pid}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = list_running_codex_desktop_process_ids()?;
        if remaining.is_empty() {
            return Ok(verified.len() as u32);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Codex Desktop processes did not exit after taskkill: {remaining:?}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn terminate_running_codex_desktop_processes(
    _expected_ids: &[u32],
) -> Result<u32, String> {
    Ok(0)
}

/// Capture the executable before stopping it, since process discovery is no
/// longer available after termination.
pub(crate) fn stop_running_codex_desktop_for_managed_lifecycle() -> Result<u32, String> {
    if let Some(executable) = detect_running_codex_main_process() {
        remember_codex_desktop_executable(&executable)?;
    }
    let process_ids = list_running_codex_desktop_process_ids()?;
    terminate_running_codex_desktop_processes(&process_ids)
}

/// Relaunch after takeover has been disabled, preserving an authorized recovery connection.
pub(crate) fn relaunch_codex_desktop_after_takeover(debug_port: Option<u16>) -> Result<(), String> {
    let executable = resolve_codex_executable()
        .ok_or_else(|| "Codex Desktop executable was not found".to_string())?;
    if let Some(debug_port) = debug_port {
        return launch_codex_with_debug_port(&executable, debug_port);
    }
    if checked_running_codex_desktop()?.is_some() {
        return Err(
            "Codex Desktop started again before its routing transition completed".to_string(),
        );
    }
    let timezone =
        crate::codex_egress_timezone::resolve_launch_timezone(&crate::settings::get_settings());
    let mut command = Command::new(&executable);
    apply_codex_launch_timezone(&mut command, timezone.as_deref());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        if let Some(aumid) = windows_launch::resolve_app_id(&executable)? {
            return windows_launch::activate(&aumid, None);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
        .spawn()
        .map(|_| {
            crate::codex_egress_timezone::mark_codex_timezone_applied();
        })
        .map_err(|error| format!("failed to relaunch {}: {error}", executable.display()))
}

#[cfg(target_os = "windows")]
pub(crate) fn resolve_windows_codex_aumid() -> Result<Option<String>, String> {
    let Some(executable) = resolve_codex_executable() else {
        return Ok(None);
    };
    windows_launch::resolve_app_id(&executable)
}

#[cfg(target_os = "windows")]
pub(crate) fn launch_windows_codex_aumid(aumid: &str, debug_port: u16) -> Result<(), String> {
    windows_launch::activate(aumid, Some(debug_port))
}

/// 按常见安装位置寻找 Codex Desktop 可执行文件。
pub(crate) fn resolve_codex_executable() -> Option<PathBuf> {
    detect_running_codex_main_process()
        .filter(|path| path.exists())
        .and_then(|path| remember_codex_desktop_executable(&path).ok().or(Some(path)))
        .or_else(read_remembered_codex_desktop_executable)
        .or_else(find_platform_codex_executable)
}

/// 按当前操作系统查找 Codex Desktop 主程序，避免把 CLI 路径混进 Desktop/CDP 解锁链路。
fn find_platform_codex_executable() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        find_latest_windows_codex_executable()
    }

    #[cfg(target_os = "macos")]
    {
        find_macos_codex_executable()
    }

    #[cfg(target_os = "linux")]
    {
        find_linux_codex_executable()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// 存储最近确认过的 Codex App shell 路径，支持 Desktop 不在常见安装目录的场景。
fn remembered_codex_desktop_executable_path() -> PathBuf {
    crate::config::get_app_config_dir().join(REMEMBERED_CODEX_DESKTOP_EXECUTABLE_FILENAME)
}

/// 判断路径文件名是否是当前平台的 Desktop shell，而不是小写 CLI/app-server。
#[cfg(target_os = "windows")]
fn is_codex_desktop_executable_name(name: &str) -> bool {
    name == "Codex.exe" || name == "ChatGPT.exe"
}

/// Windows 下进一步约束统一 `ChatGPT.exe` 必须来自 `OpenAI.Codex` MSIX 包目录。
///
/// 旧版 `Codex.exe` 仍兼容独立安装目录；新版壳使用了通用文件名，若不校验祖先目录，
/// 会把用户安装的独立 ChatGPT 应用错误地当成 Codex App。
#[cfg(target_os = "windows")]
fn is_codex_desktop_executable_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !is_codex_desktop_executable_name(name) {
        return false;
    }
    if name == "Codex.exe" {
        return true;
    }
    path.ancestors().any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("OpenAI.Codex_") || name.starts_with("OpenAI.Codex.Preview_")
            })
    })
}

/// macOS 统一壳可能叫 Codex 或 ChatGPT；必须回到 bundle 元数据校验身份与实际主程序。
#[cfg(target_os = "macos")]
fn is_codex_desktop_executable_path(path: &Path) -> bool {
    macos_codex_bundle_for_executable(path).is_some()
}

/// Linux 等平台沿用文件名级别的 Desktop shell 校验。
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn is_codex_desktop_executable_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_codex_desktop_executable_name)
}

/// 判断路径文件名是否是当前平台的 Desktop shell，而不是小写 CLI/app-server。
#[cfg(target_os = "linux")]
fn is_codex_desktop_executable_name(name: &str) -> bool {
    name == "Codex" || (name.starts_with("Codex") && name.ends_with(".AppImage"))
}

/// 判断路径文件名是否是当前平台的 Desktop shell，而不是小写 CLI/app-server。
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn is_codex_desktop_executable_name(_name: &str) -> bool {
    false
}

/// 校验 Desktop 主程序路径，避免把小写 CLI/app-server `codex` 当成 Electron shell。
///
/// 这不是禁用 CLI 支持；CLI/app-server 修复走 `config.toml`、`model_catalog_json`
/// 和 `/v1/models`，而不是 Desktop renderer 的 CDP 注入入口。
fn canonical_codex_desktop_executable_path(path: &Path) -> Result<PathBuf, String> {
    if !path.exists() {
        return Err(format!(
            "Codex Desktop executable does not exist: {}",
            path.display()
        ));
    }
    if !is_codex_desktop_executable_path(path) {
        return Err(format!(
            "Detected file is not Codex Desktop's platform shell executable: {}",
            path.display()
        ));
    }
    path.canonicalize().map_err(|error| {
        format!(
            "Failed to resolve Codex Desktop executable {}: {error}",
            path.display()
        )
    })
}

/// 读取上次从运行中 Desktop 捕获到的已校验主程序路径。
fn read_remembered_codex_desktop_executable() -> Option<PathBuf> {
    read_remembered_codex_desktop_executable_from(&remembered_codex_desktop_executable_path())
}

/// 从指定状态文件读取记住的 Desktop 主程序路径，便于测试隔离。
fn read_remembered_codex_desktop_executable_from(state_path: &Path) -> Option<PathBuf> {
    let value = crate::config::read_json_file::<Value>(state_path).ok()?;
    let executable = value
        .get("codex_executable")
        .or_else(|| value.get("codexExecutable"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)?;
    canonical_codex_desktop_executable_path(&executable).ok()
}

/// 记住已运行的 Desktop shell 路径；失败只影响下一次自动启动，不影响本次诊断返回。
fn remember_codex_desktop_executable(path: &Path) -> Result<PathBuf, String> {
    let executable = canonical_codex_desktop_executable_path(path)?;
    remember_codex_desktop_executable_at(&remembered_codex_desktop_executable_path(), &executable)
}

/// 将已校验的 Desktop 主程序路径写入指定状态文件，便于测试隔离。
fn remember_codex_desktop_executable_at(
    state_path: &Path,
    executable: &Path,
) -> Result<PathBuf, String> {
    let executable = canonical_codex_desktop_executable_path(executable)?;
    crate::config::write_json_file(
        state_path,
        &json!({
            "codex_executable": executable.display().to_string(),
        }),
    )
    .map_err(|error| {
        format!(
            "Failed to remember Codex Desktop executable at {}: {error}",
            state_path.display()
        )
    })?;
    Ok(executable)
}

/// macOS 上通过稳定 bundle identifier 找到运行中的 Codex/ChatGPT 统一壳。
#[cfg(target_os = "macos")]
fn detect_running_macos_codex_main_process() -> Option<PathBuf> {
    let script = format!(
        r#"
tell application "System Events"
  set matches to application processes whose bundle identifier is "{}"
  if (count of matches) is 0 then return ""
  try
    return POSIX path of (application file of item 1 of matches)
  end try
end tell
"#,
        CODEX_DESKTOP_BUNDLE_IDENTIFIER
    );
    if let Some(bundle) = command_stdout_trimmed(Command::new("osascript").arg("-e").arg(script))
        .filter(|path| !path.is_empty())
    {
        if let Some(executable) = macos_codex_bundle_executable(Path::new(&bundle)) {
            if let Ok(executable) = canonical_codex_desktop_executable_path(&executable) {
                return Some(executable);
            }
        }
    }

    let mut saw_codex_process = false;
    for process_name in ["Codex", "ChatGPT"] {
        for pid in command_stdout_lines(Command::new("pgrep").args(["-x", process_name])) {
            saw_codex_process = true;
            let path = command_stdout_trimmed(Command::new("ps").args(["-p", &pid, "-o", "comm="]));
            let Some(path) = path.filter(|path| !path.is_empty()) else {
                continue;
            };
            if let Ok(executable) = canonical_codex_desktop_executable_path(Path::new(&path)) {
                return Some(executable);
            }
        }
    }
    if saw_codex_process {
        return find_macos_codex_executable();
    }
    None
}

/// Linux 上通过 `/proc/<pid>/exe` 找到运行中的大写 Desktop/AppImage 主进程。
#[cfg(target_os = "linux")]
fn detect_running_linux_codex_main_process() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name
            .to_str()
            .filter(|pid| pid.as_bytes().iter().all(|byte| byte.is_ascii_digit()))
        else {
            continue;
        };
        let Ok(executable) = std::fs::read_link(Path::new("/proc").join(pid).join("exe")) else {
            continue;
        };
        if let Ok(executable) = canonical_codex_desktop_executable_path(&executable) {
            return Some(executable);
        }
    }
    None
}

/// 查找 macOS 常见 Codex.app 安装位置和 Spotlight 索引结果。
#[cfg(target_os = "macos")]
fn find_macos_codex_executable() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for bundle in macos_codex_common_bundle_candidates() {
        if let Some(executable) = macos_codex_bundle_executable(&bundle) {
            push_codex_desktop_executable_candidate(&mut candidates, Vec::new(), executable);
        }
    }
    for bundle in command_stdout_lines(Command::new("mdfind").arg(format!(
        "kMDItemCFBundleIdentifier == '{}' || kMDItemFSName == 'Codex.app'",
        CODEX_DESKTOP_BUNDLE_IDENTIFIER
    ))) {
        if let Some(executable) = macos_codex_bundle_executable(Path::new(&bundle)) {
            push_codex_desktop_executable_candidate(&mut candidates, Vec::new(), executable);
        }
    }

    candidates.pop().map(|(_, executable)| executable)
}

/// macOS 常见应用目录候选，覆盖系统级和用户级安装。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_codex_common_bundle_candidates() -> Vec<PathBuf> {
    let mut bundles = vec![
        PathBuf::from("/Applications/Codex.app"),
        PathBuf::from("/Applications/ChatGPT.app"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let applications = PathBuf::from(home).join("Applications");
        bundles.push(applications.join("Codex.app"));
        bundles.push(applications.join("ChatGPT.app"));
    }
    bundles
}

/// 以 bundle 的稳定身份和声明的主程序名构造候选，拒绝路径穿越与独立 ChatGPT。
#[cfg(any(target_os = "macos", test))]
fn macos_codex_bundle_executable_from_metadata(
    bundle: &Path,
    bundle_identifier: &str,
    executable_name: &str,
) -> Option<PathBuf> {
    if bundle_identifier.trim() != CODEX_DESKTOP_BUNDLE_IDENTIFIER {
        return None;
    }
    let executable_name = executable_name.trim();
    let executable_path = Path::new(executable_name);
    if executable_name.is_empty()
        || executable_path.file_name().and_then(|name| name.to_str()) != Some(executable_name)
        || executable_path.components().count() != 1
    {
        return None;
    }
    Some(bundle.join("Contents").join("MacOS").join(executable_name))
}

/// 读取 macOS bundle 的 Info.plist 字段；使用系统绝对路径，避免 GUI PATH 差异。
#[cfg(target_os = "macos")]
fn macos_bundle_info_value(bundle: &Path, key: &str) -> Option<String> {
    let info_plist = bundle.join("Contents").join("Info.plist");
    command_stdout_trimmed(
        Command::new("/usr/bin/plutil")
            .arg("-extract")
            .arg(key)
            .arg("raw")
            .arg("-o")
            .arg("-")
            .arg(info_plist),
    )
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

/// 从 macOS `.app` 的真实元数据解析 Desktop 主二进制路径。
#[cfg(target_os = "macos")]
fn macos_codex_bundle_executable(bundle: &Path) -> Option<PathBuf> {
    let bundle_identifier = macos_bundle_info_value(bundle, "CFBundleIdentifier")?;
    let executable_name = macos_bundle_info_value(bundle, "CFBundleExecutable")?;
    macos_codex_bundle_executable_from_metadata(bundle, &bundle_identifier, &executable_name)
}

/// 找到受支持的顶层包装；Framework 内部 Service.app 不会提前截断搜索。
#[cfg(any(target_os = "macos", test))]
fn macos_codex_bundle_ancestor(executable: &Path) -> Option<PathBuf> {
    executable.ancestors().find_map(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .filter(|name| *name == "Codex.app" || *name == "ChatGPT.app")
            .map(|_| path.to_path_buf())
    })
}

/// 如果路径属于 bundle 元数据声明的主程序，返回对应 bundle，便于使用 `open` 启动。
#[cfg(target_os = "macos")]
fn macos_codex_bundle_for_executable(executable: &Path) -> Option<PathBuf> {
    let bundle = macos_codex_bundle_ancestor(executable)?;
    let declared_executable = macos_codex_bundle_executable(&bundle)?;
    (declared_executable == executable).then_some(bundle)
}

/// 查找 Linux 常见 Desktop/AppImage 安装位置，避免把小写 CLI `codex` 当成 Desktop。
#[cfg(target_os = "linux")]
fn find_linux_codex_executable() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for binary in ["Codex", "Codex.AppImage"] {
        for path in command_stdout_lines(Command::new("which").args(["-a", binary])) {
            push_codex_desktop_executable_candidate(
                &mut candidates,
                Vec::new(),
                PathBuf::from(path),
            );
        }
    }
    for path in linux_codex_common_executable_candidates() {
        push_codex_desktop_executable_candidate(&mut candidates, Vec::new(), path);
    }
    for path in linux_desktop_entry_executable_candidates() {
        push_codex_desktop_executable_candidate(&mut candidates, Vec::new(), path);
    }

    candidates.pop().map(|(_, executable)| executable)
}

/// Linux 常见安装目录候选，覆盖 PATH 之外的 AppImage 和 `/opt` 安装。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_codex_common_executable_candidates() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/usr/local/bin/Codex"),
        PathBuf::from("/usr/bin/Codex"),
        PathBuf::from("/opt/Codex/Codex"),
        PathBuf::from("/opt/OpenAI/Codex/Codex"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        paths.extend([
            home.join(".local").join("bin").join("Codex"),
            home.join(".local").join("bin").join("Codex.AppImage"),
            home.join("Applications").join("Codex"),
            home.join("Applications").join("Codex.AppImage"),
        ]);
    }
    paths
}

/// 从 Linux `.desktop` 文件中提取绝对路径 Exec 候选。
#[cfg(target_os = "linux")]
fn linux_desktop_entry_executable_candidates() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/usr/share/applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(
            PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("applications"),
        );
    }

    let mut candidates = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_ascii_lowercase().contains("codex"))
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            candidates.extend(
                linux_desktop_entry_exec_values(&text)
                    .into_iter()
                    .map(PathBuf::from),
            );
        }
    }
    candidates
}

/// 解析 `.desktop` 文件中的绝对路径 Exec 值，忽略 flatpak/snap 包装命令。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_desktop_entry_exec_values(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("Exec="))
        .filter_map(|exec| exec.split_whitespace().next())
        .filter(|path| path.starts_with('/'))
        .map(ToOwned::to_owned)
        .collect()
}

/// 运行命令并返回非空输出行，供平台探测脚本复用。
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn command_stdout_lines(command: &mut Command) -> Vec<String> {
    command_stdout_trimmed(command)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 运行命令并返回去空白后的标准输出，命令失败时按无结果处理。
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn command_stdout_trimmed(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// 在 WindowsApps 中选择版本最新的 Codex Desktop。
#[cfg(target_os = "windows")]
fn find_latest_windows_codex_executable() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    collect_registry_codex_executable_candidates(&mut candidates);
    collect_path_codex_executable_candidates(&mut candidates);
    collect_windowsapps_codex_executable_candidates(&mut candidates);
    collect_appx_codex_executable_candidates(&mut candidates);
    collect_local_windows_codex_executable_candidates(&mut candidates);

    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    candidates.pop().map(|(_, executable)| executable)
}

/// 从 Windows App Paths 注册表读取显式应用路径，覆盖独立安装器注册的 Desktop。
#[cfg(target_os = "windows")]
fn collect_registry_codex_executable_candidates(candidates: &mut Vec<(Vec<u32>, PathBuf)>) {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let root = RegKey::predef(hive);
        for subkey in [
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Codex.exe",
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths\Codex.exe",
        ] {
            let Ok(key) = root.open_subkey(subkey) else {
                continue;
            };
            let Ok(path) = key.get_value::<String, _>("") else {
                continue;
            };
            push_codex_desktop_executable_candidate(candidates, Vec::new(), PathBuf::from(path));
        }
    }
}

/// 从 PATH 中查找大写 Desktop `Codex.exe`，兼容用户手动加入 PATH 的独立安装。
#[cfg(target_os = "windows")]
fn collect_path_codex_executable_candidates(candidates: &mut Vec<(Vec<u32>, PathBuf)>) {
    let script = r#"
Get-Command Codex.exe -All -ErrorAction SilentlyContinue |
  Where-Object { $_.Name -ceq 'Codex.exe' -and $_.Source } |
  Select-Object -ExpandProperty Source |
  ConvertTo-Json -Compress
"#;
    for path in powershell_json_string_list(script) {
        push_codex_desktop_executable_candidate(candidates, Vec::new(), PathBuf::from(path));
    }
}

/// 扫描 WindowsApps 包目录，收集可启动 Codex App renderer 的 shell 候选。
#[cfg(target_os = "windows")]
fn collect_windowsapps_codex_executable_candidates(candidates: &mut Vec<(Vec<u32>, PathBuf)>) {
    let mut roots = Vec::new();
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(program_files).join("WindowsApps"));
    }
    if let Some(program_files) = std::env::var_os("ProgramW6432") {
        roots.push(PathBuf::from(program_files).join("WindowsApps"));
    }
    roots.push(PathBuf::from(r"C:\Program Files\WindowsApps"));
    roots.sort();
    roots.dedup();

    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.contains("Codex") {
                continue;
            }
            for executable in windows_codex_package_executable_candidates(&path) {
                if push_codex_desktop_executable_candidate(
                    candidates,
                    version_tuple_from_package_name(name),
                    executable,
                ) {
                    break;
                }
            }
        }
    }
}

/// `Get-AppxPackage` 返回的 Codex Windows App 安装摘要。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WindowsCodexAppxPackage {
    package_full_name: Option<String>,
    version: Option<String>,
    install_location: Option<String>,
}

/// 通过 MSIX 安装元数据寻找 Codex Desktop，覆盖 WindowsApps 目录不可枚举的场景。
#[cfg(target_os = "windows")]
fn collect_appx_codex_executable_candidates(candidates: &mut Vec<(Vec<u32>, PathBuf)>) {
    let script = r#"
$packages = @()
$packages += Get-AppxPackage -Name OpenAI.Codex -ErrorAction SilentlyContinue
$packages += Get-AppxPackage -Name *Codex* -ErrorAction SilentlyContinue
try { $packages += Get-AppxPackage -AllUsers -Name *Codex* -ErrorAction SilentlyContinue } catch {}
$packages |
  Where-Object { $_.InstallLocation -and ($_.Name -like '*Codex*' -or $_.PackageFullName -like '*Codex*' -or $_.PackageFamilyName -like '*Codex*') } |
  Sort-Object PackageFullName -Unique |
  Select-Object Name,PackageFullName,PackageFamilyName,Version,InstallLocation |
  ConvertTo-Json -Compress
"#;
    let Some(value) = powershell_json_value(script) else {
        return;
    };
    let packages = if value.is_array() {
        serde_json::from_value::<Vec<WindowsCodexAppxPackage>>(value)
    } else {
        serde_json::from_value::<WindowsCodexAppxPackage>(value).map(|package| vec![package])
    };
    let Ok(packages) = packages else {
        return;
    };
    for package in packages {
        let Some(root) = package
            .install_location
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
        else {
            continue;
        };
        let sort_key = package
            .version
            .as_deref()
            .map(version_tuple_from_text)
            .or_else(|| {
                package
                    .package_full_name
                    .as_deref()
                    .map(version_tuple_from_package_name)
                    .filter(|version| !version.is_empty())
            })
            .unwrap_or_default();
        for executable in windows_codex_package_executable_candidates(&root) {
            if push_codex_desktop_executable_candidate(candidates, sort_key.clone(), executable) {
                break;
            }
        }
    }
}

/// WindowsApps 包内的 Codex Desktop 可执行文件候选路径。
///
/// MSIX 包布局随版本变化过：新版统一应用壳是 `app/ChatGPT.exe`，旧版则可能在
/// `app/Codex.exe` 或 `app/resources/Codex.exe`。小写 `codex.exe` 仍是 CLI/app-server，
/// 不参与 renderer/CDP 修复链路。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_codex_package_executable_candidates(package_root: &Path) -> Vec<PathBuf> {
    let mut candidates = appx_manifest_codex_executable_candidates(package_root);
    candidates.extend([
        package_root.join("app").join("ChatGPT.exe"),
        package_root.join("app").join("Codex.exe"),
        package_root.join("app").join("resources").join("Codex.exe"),
        package_root.join("ChatGPT.exe"),
        package_root.join("Codex.exe"),
    ]);
    dedupe_paths(candidates)
}

#[cfg(target_os = "windows")]
fn collect_local_windows_codex_executable_candidates(candidates: &mut Vec<(Vec<u32>, PathBuf)>) {
    let mut roots = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let local_app_data = PathBuf::from(local_app_data);
        let root = local_app_data.join("OpenAI").join("Codex");
        roots.push(root.clone());
        roots.push(root.join("app"));
        roots.push(local_app_data.join("Programs").join("OpenAI").join("Codex"));
        roots.push(local_app_data.join("Programs").join("Codex"));
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        let program_files = PathBuf::from(program_files);
        roots.push(program_files.join("OpenAI").join("Codex"));
        roots.push(program_files.join("Codex"));
    }
    if let Some(program_w6432) = std::env::var_os("ProgramW6432") {
        roots.push(PathBuf::from(program_w6432).join("OpenAI").join("Codex"));
    }
    if let Some(program_files_x86) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(
            PathBuf::from(program_files_x86)
                .join("OpenAI")
                .join("Codex"),
        );
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        roots.push(
            PathBuf::from(user_profile)
                .join("scoop")
                .join("apps")
                .join("codex")
                .join("current"),
        );
    }

    for root in roots {
        push_codex_desktop_executable_candidate(candidates, Vec::new(), root.join("Codex.exe"));
    }
}

/// 从 AppxManifest.xml 读取 Desktop 应用声明的 Executable，减少对包内部目录结构的猜测。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn appx_manifest_codex_executable_candidates(package_root: &Path) -> Vec<PathBuf> {
    let manifest_path = package_root.join("AppxManifest.xml");
    let Ok(text) = std::fs::read_to_string(manifest_path) else {
        return Vec::new();
    };
    appx_manifest_codex_executable_values(&text)
        .into_iter()
        .map(|relative| package_root.join(relative.replace('/', "\\")))
        .collect()
}

/// 提取 manifest 中 Codex App shell 的相对路径；小写 CLI/app-server `codex.exe` 不参与。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn appx_manifest_codex_executable_values(text: &str) -> Vec<String> {
    let Ok(regex) = regex::Regex::new(r#"Executable\s*=\s*"([^"]+)""#) else {
        return Vec::new();
    };
    regex
        .captures_iter(text)
        .filter_map(|captures| captures.get(1).map(|value| value.as_str().trim()))
        .filter(|value| {
            Path::new(value)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "Codex.exe" || name == "ChatGPT.exe")
        })
        .map(ToOwned::to_owned)
        .collect()
}

/// 校验并加入候选，统一过滤小写 CLI/app-server 路径和不存在的路径。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn push_codex_desktop_executable_candidate(
    candidates: &mut Vec<(Vec<u32>, PathBuf)>,
    version: Vec<u32>,
    path: PathBuf,
) -> bool {
    let Ok(path) = canonical_codex_desktop_executable_path(&path) else {
        return false;
    };
    if !candidates
        .iter()
        .any(|(_, existing)| paths_equal_ignore_ascii_case(existing, &path))
    {
        candidates.push((version, path));
    }
    true
}

/// 去重候选路径，保留原始优先级顺序。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut deduped = Vec::new();
    for path in paths {
        if !deduped
            .iter()
            .any(|existing: &PathBuf| paths_equal_ignore_ascii_case(existing, &path))
        {
            deduped.push(path);
        }
    }
    deduped
}

/// 执行 PowerShell 并解析 JSON 输出，统一处理空输出和脚本失败。
#[cfg(target_os = "windows")]
fn powershell_json_value(script: &str) -> Option<Value> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const POWERSHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
    let mut command = crate::powershell::command();
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW);
    let output = command_output_with_timeout(&mut command, POWERSHELL_COMMAND_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(&stdout).ok()
}

/// Wait for a command without leaving a timed-out child behind.
///
/// Output pipes are drained concurrently so a verbose command cannot block on a
/// full pipe while this thread polls its process state.
pub(crate) fn command_output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Option<Output> {
    use std::io::Read;
    use std::sync::mpsc;
    use std::thread;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take().expect("stdout was configured as piped");
    let mut stderr = child.stderr.take().expect("stderr was configured as piped");
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        terminate_and_reap_child(&mut child);
        return None;
    };
    let (sender, receiver) = mpsc::channel();
    let stdout_sender = sender.clone();
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout_sender.send((true, stdout.read_to_end(&mut output).map(|_| output)));
    });
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = sender.send((false, stderr.read_to_end(&mut output).map(|_| output)));
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // `try_wait` already observed termination. `wait` is retained
                // here to make the reap guarantee explicit for every exit path.
                let _ = child.wait();
                break status;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    terminate_and_reap_child(&mut child);
                    return None;
                }
                thread::sleep(Duration::from_millis(20).min(deadline - now));
            }
            Err(_) => {
                terminate_and_reap_child(&mut child);
                return None;
            }
        }
    };

    // A descendant may inherit a pipe even after PowerShell exits. Bound the
    // output drain by the same deadline instead of joining a stuck reader.
    let mut stdout = None;
    let mut stderr = None;
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (is_stdout, result) = receiver.recv_timeout(remaining).ok()?;
        if is_stdout {
            stdout = Some(result.ok()?);
        } else {
            stderr = Some(result.ok()?);
        }
    }
    Some(Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}

fn terminate_and_reap_child(child: &mut Child) {
    // If the process exited between `try_wait` and `kill`, `wait` still reaps it.
    let _ = child.kill();
    let _ = child.wait();
}

/// 解析 PowerShell 输出的字符串或字符串数组 JSON。
#[cfg(target_os = "windows")]
fn powershell_json_string_list(script: &str) -> Vec<String> {
    match powershell_json_value(script) {
        Some(Value::String(value)) => vec![value],
        Some(Value::Array(values)) => values
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Windows 路径比较需要忽略大小写；非 Windows 测试也复用该规则验证候选去重。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn paths_equal_ignore_ascii_case(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

/// 从版本号文本解析排序 key，兼容 MSIX 包名和 `Get-AppxPackage Version` 字段。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn version_tuple_from_text(version: &str) -> Vec<u32> {
    version
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok())
        .collect::<Vec<_>>()
}

/// 从 WindowsApps 包目录名解析版本号，供排序使用。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn version_tuple_from_package_name(name: &str) -> Vec<u32> {
    name.split('_')
        .nth(1)
        .map(version_tuple_from_text)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_tests_do_not_schedule_live_request_health_warning_sync() {
        let scheduled = std::cell::Cell::new(false);
        schedule_codex_request_health_warning_sync(|| scheduled.set(true));
        assert!(
            !scheduled.get(),
            "unit tests must not inject warnings into the running Codex app"
        );
    }

    /// 返回当前测试平台的 Desktop 主程序文件名。
    fn desktop_test_executable_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "Codex.exe"
        } else {
            "Codex"
        }
    }

    /// 返回当前测试平台应被拒绝的小写 CLI/app-server 文件名。
    fn cli_test_executable_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "codex.exe"
        } else {
            "codex"
        }
    }

    #[test]
    fn codex_startup_toggle_is_explicit_and_idempotent() {
        assert!(!should_launch_codex_desktop_with_ccswitch(false, false));
        assert!(!should_launch_codex_desktop_with_ccswitch(false, true));
        assert!(should_launch_codex_desktop_with_ccswitch(true, false));
        assert!(!should_launch_codex_desktop_with_ccswitch(true, true));
    }

    #[test]
    fn codex_launch_timezone_is_scoped_to_the_child_command() {
        let mut command = Command::new("codex-desktop-placeholder");
        apply_codex_launch_timezone(&mut command, Some("Asia/Taipei"));

        let timezone = command
            .get_envs()
            .find_map(|(key, value)| {
                (key == "TZ").then(|| value.map(|value| value.to_string_lossy().to_string()))
            })
            .flatten();
        assert_eq!(timezone.as_deref(), Some("Asia/Taipei"));

        let mut disabled = Command::new("codex-desktop-placeholder");
        apply_codex_launch_timezone(&mut disabled, None);
        assert!(!disabled.get_envs().any(|(key, _)| key == "TZ"));
    }

    #[test]
    fn codex_runtime_timezone_is_read_from_the_renderer_value() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "timezone": "Asia/Taipei",
                        "utcOffsetMinutes": 480
                    }
                }
            }
        });

        let timezone =
            codex_runtime_timezone_from_evaluation(&evaluation).expect("valid runtime timezone");
        assert_eq!(timezone.timezone, "Asia/Taipei");
        assert_eq!(timezone.utc_offset, "+08:00");
    }

    #[test]
    fn codex_renderer_timezone_override_uses_the_configured_iana_identifier() {
        assert_eq!(
            codex_timezone_override_parameters("America/Los_Angeles"),
            json!({ "timezoneId": "America/Los_Angeles" })
        );
    }

    /// 按当前平台构造一个能通过 Desktop 主程序校验的测试文件。
    ///
    /// Windows/Linux 是文件名级校验，直接写文件即可；macOS 要求 bundle 元数据
    /// （CFBundleIdentifier=com.openai.codex + CFBundleExecutable），构造最小
    /// Codex.app 结构（44b9de42 起 macOS 校验以 bundle 身份为准）。
    fn write_desktop_test_executable(dir: &Path) -> PathBuf {
        let name = desktop_test_executable_name();
        if cfg!(target_os = "macos") {
            let bundle = dir.join("Codex.app");
            let contents = bundle.join("Contents");
            let macos_dir = contents.join("MacOS");
            std::fs::create_dir_all(&macos_dir).expect("create fake bundle MacOS dir");
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>{name}</string>
    <key>CFBundleIdentifier</key>
    <string>{CODEX_DESKTOP_BUNDLE_IDENTIFIER}</string>
</dict>
</plist>
"#
                ),
            )
            .expect("write fake bundle Info.plist");
            let executable = macos_dir.join(name);
            std::fs::write(&executable, "").expect("write fake bundle executable");
            executable
        } else {
            let executable = dir.join(name);
            std::fs::write(&executable, "").expect("write desktop exe");
            executable
        }
    }

    #[test]
    fn catalog_projection_accepts_model_and_slug_fields() {
        let value = json!({
            "models": [
                { "model": "qwen3.6", "display_name": "Qwen 3.6" },
                { "slug": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" },
                { "id": "gpt-5.4-mini" }
            ]
        });
        let (names, models) = codex_model_entries_from_catalog_value(&value);
        assert_eq!(names, vec!["qwen3.6", "deepseek-v4-flash", "gpt-5.4-mini"]);
        assert!(models.iter().all(|model| model["hidden"] == false));
        assert_eq!(models[0]["displayName"], "Qwen 3.6");
    }

    #[test]
    fn catalog_projection_withholds_ambiguous_identities_before_exclusions() {
        for field in ["model", "id"] {
            for enabled in [true, false] {
                for reverse in [true, false] {
                    let first = json!({ "model": "GPT-6.2-Sol" });
                    let mut second = json!({ "enabled": enabled });
                    second[field] = json!(" gpt-6.2-SOL ");
                    let mut entries = vec![first, second];
                    if reverse {
                        entries.reverse();
                    }
                    entries.push(json!({ "slug": " legacy-slug " }));
                    entries.push(json!({ "name": " legacy-name " }));

                    let (names, models) =
                        codex_model_entries_from_catalog_value(&json!({ "models": entries }));

                    assert_eq!(names, vec!["legacy-slug", "legacy-name"]);
                    assert_eq!(models.len(), 2);
                }
            }
        }
    }

    #[test]
    fn catalog_projection_prefers_public_ids_and_keeps_distinct_upstream_routes() {
        for enabled in [true, false] {
            let value = json!({
                "models": [
                    { "slug": " SHARED " },
                    { "name": "shared" },
                    { "id": "shared", "slug": "upstream", "enabled": enabled },
                    { "model": "one", "upstreamModel": "upstream" },
                    { "model": "two", "upstreamModel": "upstream" }
                ]
            });
            let (names, models) = codex_model_entries_from_catalog_value(&value);
            let expected = if enabled {
                vec!["shared", "one", "two"]
            } else {
                vec!["one", "two"]
            };

            assert_eq!(names, expected);
            assert_eq!(models.len(), expected.len());
        }
    }

    #[test]
    fn catalog_projection_excludes_disabled_models() {
        let value = json!({
            "models": [
                { "model": "included-model", "enabled": true },
                { "model": "excluded-model", "enabled": false },
                { "model": "legacy-model" }
            ]
        });

        let (names, models) = codex_model_entries_from_catalog_value(&value);

        assert_eq!(names, vec!["included-model", "legacy-model"]);
        assert_eq!(
            models
                .iter()
                .filter_map(|model| model.get("model").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["included-model", "legacy-model"]
        );
        let projection = codex_model_catalog_projection_from_value(
            &json!({
                "models": [{ "model": "excluded-model", "enabled": false }]
            }),
            None,
            None,
        )
        .expect("structurally valid catalog remains authoritative after exclusions");
        assert!(projection.catalog_available);
        assert!(projection.model_names.is_empty());
    }

    #[test]
    fn catalog_projection_does_not_invent_unknown_reasoning_defaults() {
        let value = json!({
            "models": [{ "model": "unknown-third-party", "display_name": "Unknown" }]
        });
        let (_, models) = codex_model_entries_from_catalog_value(&value);

        assert!(models[0].get("defaultReasoningEffort").is_none());
        assert!(models[0].get("supportedReasoningEfforts").is_none());
    }

    #[test]
    fn canonical_projection_rejects_top_level_arrays_but_inline_fallback_accepts_them() {
        let legacy_array = json!([{"model": "legacy-model"}]);
        assert!(codex_model_catalog_projection_from_value(&legacy_array, None, None).is_none());

        let fallback = codex_model_catalog_projection_from_value_with_shape(
            &legacy_array,
            None,
            Some("codex_model_router_v2".to_string()),
            None,
            true,
        )
        .expect("inline fallback may use the native array shape");
        assert_eq!(fallback.model_names, vec!["legacy-model"]);
        assert!(!fallback.model_names.is_empty());
    }

    #[test]
    /// 结构上完整的空目录必须阻止陈旧 cache 或内联目录回退。
    fn catalog_projection_preserves_authoritative_empty_and_accepts_malformed_fallback_source() {
        let empty = json!({ "models": [] });
        let empty_projection = codex_model_catalog_projection_from_value(&empty, None, None)
            .expect("empty catalog is an authoritative projection");
        assert!(empty_projection.catalog_available);
        assert!(empty_projection.model_names.is_empty());

        let fallback = json!({
            "models": [
                { "model": "gpt-5.6-sol", "display_name": "GPT-5.6-Sol" },
                { "model": "qwen3.6", "display_name": "Qwen3.6 Local" }
            ]
        });
        let projection = codex_model_catalog_projection_from_value(
            &fallback,
            Some("qwen3.6".to_string()),
            Some("codex_model_router_v2".to_string()),
        )
        .expect("fallback catalog projection");

        assert_eq!(
            projection.model_names,
            vec!["gpt-5.6-sol".to_string(), "qwen3.6".to_string()]
        );
        assert_eq!(projection.default_model.as_deref(), Some("qwen3.6"));
        assert!(projection.catalog_available);
        assert!(
            codex_model_catalog_projection_from_value(&json!({ "unexpected": true }), None, None)
                .is_none(),
            "malformed catalog values remain unavailable and may use a fallback source"
        );
    }

    #[test]
    fn catalog_source_selection_rejects_cross_provider_catalogs_and_caches() {
        let stale_catalog = json!({
            "ccSwitchModelProvider": "old-provider",
            "models": [{"model": "old-model"}]
        });
        let stale_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "old-provider",
            "models": [{"model": "old-cache-model"}]
        });
        let inline = json!({"models": [{"model": "current-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            Some(&stale_catalog),
            Some(&stale_cache),
            Some(&inline),
            Some("current-model".into()),
            Some("current-provider".into()),
            None,
        )
        .expect("current provider inline fallback");
        assert_eq!(projection.model_names, vec!["current-model"]);
        assert!(select_cc_switch_model_catalog_projection(
            Some(&stale_catalog),
            Some(&stale_cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());
    }

    #[test]
    fn catalog_source_selection_requires_provider_binding_for_fallback_cache() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "models": [{"model": "unknown-owner-model"}]
        });
        assert!(select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());

        let current_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": [{"model": "current-model"}]
        });
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&current_cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .expect("same-provider fallback cache");
        assert_eq!(projection.model_names, vec!["current-model"]);
    }

    #[test]
    fn catalog_source_selection_retains_bound_and_legacy_authoritative_empty_catalogs() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": [{"model": "stale-model"}]
        });
        for catalog in [
            json!({"models": []}),
            json!({"ccSwitchModelProvider": "current-provider", "models": []}),
        ] {
            let projection = select_cc_switch_model_catalog_projection(
                Some(&catalog),
                Some(&cache),
                None,
                None,
                Some("current-provider".into()),
                None,
            )
            .expect("current authoritative empty catalog");
            assert!(projection.catalog_available);
            assert!(projection.model_names.is_empty());
        }
    }

    const CATALOG_REVISION_A: &str =
        "sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CATALOG_REVISION_B: &str =
        "sha256-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn catalog_source_selection_rejects_other_revisions_in_the_same_provider_bucket() {
        let provider = "codex_model_router_v2";
        let next_empty = json!({
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": []
        });
        let next_malformed = json!({
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": "malformed"
        });
        let next_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": [{"model": "next-model"}]
        });
        let current_inline = json!({"models": [{"model": "current-model"}]});

        for catalog in [Some(&next_empty), Some(&next_malformed), None] {
            let projection = select_cc_switch_model_catalog_projection(
                catalog,
                Some(&next_cache),
                Some(&current_inline),
                None,
                Some(provider.into()),
                Some(CATALOG_REVISION_A),
            )
            .expect("current TOML inline fallback");
            assert_eq!(projection.model_names, vec!["current-model"]);
            assert_eq!(
                projection.catalog_revision.as_deref(),
                Some(CATALOG_REVISION_A)
            );

            assert!(select_cc_switch_model_catalog_projection(
                catalog,
                Some(&next_cache),
                None,
                None,
                Some(provider.into()),
                Some(CATALOG_REVISION_A),
            )
            .is_none());
        }

        let projection = select_cc_switch_model_catalog_projection(
            Some(&next_empty),
            Some(&next_cache),
            Some(&current_inline),
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_B),
        )
        .expect("committed canonical empty catalog");
        assert!(projection.catalog_available);
        assert!(projection.model_names.is_empty());
        assert_eq!(
            serde_json::to_value(projection).unwrap()["catalogRevision"],
            CATALOG_REVISION_B
        );
    }

    #[test]
    fn catalog_source_selection_uses_only_the_committed_side_of_legacy_migration() {
        let provider = "custom";
        let legacy_catalog = json!({"models": [{"model": "legacy-model"}]});
        let legacy_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "models": [{"model": "legacy-cache-model"}]
        });
        let committed_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_A,
            "models": [{"model": "committed-model"}]
        });
        let inline = json!({"models": [{"model": "inline-model"}]});

        let legacy = select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&committed_cache),
            Some(&inline),
            None,
            Some(provider.into()),
            None,
        )
        .expect("legacy canonical catalog before migration commits");
        assert_eq!(legacy.model_names, vec!["legacy-model"]);
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("catalogRevision")
            .is_none());
        assert!(select_cc_switch_model_catalog_projection(
            Some(&committed_cache),
            Some(&committed_cache),
            None,
            None,
            Some(provider.into()),
            None,
        )
        .is_none());

        let committed = select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&committed_cache),
            Some(&inline),
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_A),
        )
        .expect("bound cache after migration commits");
        assert_eq!(committed.model_names, vec!["committed-model"]);
        assert!(select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&legacy_cache),
            None,
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_A),
        )
        .is_none());
    }

    #[test]
    fn catalog_source_selection_prefers_current_inline_models_to_a_legacy_cache() {
        let provider = "custom";
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "models": [{"model": "legacy-cache-model"}]
        });
        let inline = json!({"models": [{"model": "current-inline-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some(provider.into()),
            None,
        )
        .expect("current TOML inline fallback");
        assert_eq!(projection.model_names, vec!["current-inline-model"]);
    }

    #[test]
    fn picker_catalog_load_failure_does_not_become_an_empty_installation() {
        let error = "The active Codex config changed while reading its catalog".to_string();
        let result = resolve_codex_model_picker_catalog(Err(error.clone()));

        assert_eq!(result.unwrap_err(), error);
    }

    #[test]
    fn picker_catalog_resolution_distinguishes_empty_authority_from_unmanaged_release() {
        let empty = codex_model_catalog_projection_from_value(
            &json!({"models": []}),
            None,
            Some("managed-provider".to_string()),
        )
        .expect("authoritative empty catalog");
        let (managed, released) =
            resolve_codex_model_picker_catalog(Ok(CodexModelCatalogLoadOutcome::Managed(empty)))
                .expect("managed empty catalog is usable");
        assert!(managed.catalog_available);
        assert!(managed.model_names.is_empty());
        assert!(!released);

        let (unmanaged, released) =
            resolve_codex_model_picker_catalog(Ok(CodexModelCatalogLoadOutcome::Unmanaged {
                model_provider: Some("openai".to_string()),
            }))
            .expect("unmanaged config releases picker ownership");
        assert_eq!(unmanaged.model_provider.as_deref(), Some("openai"));
        assert!(!unmanaged.catalog_available);
        assert!(released);
    }

    #[test]
    fn catalog_source_selection_does_not_treat_empty_fallbacks_as_usable() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": []
        });
        let inline = json!({"models": []});
        assert!(select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());

        let inline = json!({"models": [{"model": "current-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some("current-provider".into()),
            None,
        )
        .expect("empty cache must not shadow usable inline models");
        assert!(projection.catalog_available);
        assert_eq!(projection.model_names, vec!["current-model"]);
    }

    #[test]
    fn catalog_payload_selection_preserves_only_same_provider_usable_catalogs() {
        let previous = json!({
            "modelProvider": "codex_model_router_v2",
            "catalogAvailable": true,
            "defaultModel": "sol-relay",
            "modelNames": ["sol-relay"],
            "models": [{"model": "sol-relay"}]
        });
        let unavailable_same_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": false,
                "defaultModel": null,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(
            unavailable_same_provider["modelNames"],
            json!(["sol-relay"])
        );
        assert_eq!(unavailable_same_provider["catalogAvailable"], true);
        let released_same_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({"modelProvider": "codex_model_router_v2", "catalogAvailable": false,
                "catalogReleased": true, "modelNames": [], "models": []}),
        );
        assert_eq!(released_same_provider["catalogAvailable"], false);
        assert_eq!(released_same_provider["modelNames"], json!([]));

        let unavailable_other_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({
                "modelProvider": "openrouter",
                "catalogAvailable": false,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(unavailable_other_provider["modelNames"], json!([]));
        assert_eq!(unavailable_other_provider["catalogAvailable"], false);

        let authoritative_empty = run_catalog_payload_selection_probe(
            previous,
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": true,
                "defaultModel": null,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(authoritative_empty["modelNames"], json!([]));
        assert_eq!(authoritative_empty["models"], json!([]));
        assert_eq!(authoritative_empty["catalogAvailable"], true);
    }

    #[test]
    fn live_catalog_ownership_requires_valid_pointer_and_preserves_managed_snapshot() {
        let error = parse_codex_live_config_snapshot(
            "experimental_bearer_token = \"redacted-secret-marker\" trailing-invalid",
        )
        .unwrap_err();
        assert!(!error.contains("redacted-secret-marker"));
        assert!(!error.contains("experimental_bearer_token"));
        let directory = tempfile::tempdir().expect("snapshot directory");
        for text in ["", "model_provider = \"custom\""] {
            let config = text.parse::<toml::Value>().unwrap();
            assert!(
                codex_catalog_path_from_live_snapshot(&config, text, directory.path())
                    .unwrap()
                    .is_none()
            );
        }
        let text = "model_catalog_json = 123";
        assert!(codex_catalog_path_from_live_snapshot(
            &text.parse().unwrap(),
            text,
            directory.path()
        )
        .is_err());
        let text =
            "model_provider = \"custom\"\nmodel_catalog_json = \"cc-switch-model-catalog.json\"";
        assert!(codex_catalog_path_from_live_snapshot(
            &text.parse().unwrap(),
            text,
            directory.path()
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn empty_marker_snapshot_resolves_managed_catalog_before_stale_fallbacks() {
        let directory = tempfile::tempdir().expect("snapshot directory");
        let config_text = "model_provider = \"custom\"\n# ccswitch-empty-model-catalog-revision: sha256-0000000000000000000000000000000000000000000000000000000000000000\n";
        let config = config_text.parse::<toml::Value>().unwrap();
        assert!(config.get("model_catalog_json").is_none());

        let path = codex_catalog_path_from_live_snapshot(&config, config_text, directory.path())
            .expect("standalone empty-catalog marker should be valid")
            .expect("marker-only snapshots resolve the managed catalog path");
        assert_eq!(
            path,
            directory
                .path()
                .join(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        );

        let stale_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "custom",
            "models": [{"model": "stale-cache-model"}]
        });
        let inline = json!({"models": [{"model": "stale-inline-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            Some(&json!({"ccSwitchModelProvider": "custom", "ccSwitchModelCatalogRevision": "sha256-0000000000000000000000000000000000000000000000000000000000000000", "models": []})),
            Some(&stale_cache),
            Some(&inline),
            None,
            Some("custom".to_owned()),
            Some("sha256-0000000000000000000000000000000000000000000000000000000000000000"),
        )
        .expect("the managed empty catalog remains authoritative");
        assert!(projection.model_names.is_empty());
        assert!(projection.catalog_available);
    }
    #[test]
    fn empty_marker_with_external_pointer_keeps_external_config_but_uses_managed_catalog() {
        let directory = tempfile::tempdir().expect("snapshot directory");
        let config_text = "model_provider = \"custom\"\nmodel_catalog_json = \"user-owned-catalog.json\"\n# ccswitch-empty-model-catalog-revision: sha256-0000000000000000000000000000000000000000000000000000000000000000\n";
        let config = config_text.parse::<toml::Value>().unwrap();

        let path = codex_catalog_path_from_live_snapshot(&config, config_text, directory.path())
            .expect("external pointers remain valid snapshots")
            .expect("marker + external pointer should use managed canonical catalog");
        assert_eq!(
            path,
            directory
                .path()
                .join(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        );
        assert_eq!(
            config
                .get("model_catalog_json")
                .and_then(toml::Value::as_str),
            Some("user-owned-catalog.json")
        );
    }

    #[test]
    fn released_model_picker_preserves_history_normalization_and_rejects_old_model_scopes() {
        let release_core = include_str!("resources/codex_desktop/model_picker_release.js");
        let scope_core = app_server_model_list_scope_core_script();
        let probe = format!(
            r#"
const normalizedCatalogProvider = (value) => typeof value === "string" && value.trim() ? value.trim() : null;
{scope_core}
{release_core}
const client = {{hostId: "local"}};
const before = captureModelListScope("model/list", {{}}, client);
releaseCodexModelPicker("codex_model_router_v2");
releaseCodexModelPicker("unmanaged-next-provider");
JSON.stringify({{
  before: Boolean(before), after: Boolean(captureModelListScope("model/list", {{}}, client)),
  priorResponseAccepted: Boolean(modelListProjectionForScope(before, client, {{}})),
  history: normalizeAppServerRequestParams("thread/list", {{limit: 20}}),
  resume: normalizeAppServerRequestParams("thread/resume", {{threadId: "thread-1"}}),
  released: state.catalogReleased,
}});
"#
        );
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({"modelProvider": "codex_model_router_v2", "catalogAvailable": true}),
            &probe,
        );
        assert_eq!(
            result,
            json!({"before": true, "after": false, "priorResponseAccepted": false,
            "history": {"limit": 20, "modelProviders": []}, "resume": {"threadId": "thread-1", "modelProvider": "unmanaged-next-provider"}, "released": true})
        );
    }

    #[test]
    fn unmanaged_manual_compatibility_still_runs_history_sync_and_installs_request_patch() {
        let script = build_model_picker_unlock_script_with_state(
            &CodexModelCatalogProjection::empty(),
            true,
        );
        assert!(script.contains("if (true) incomingPayload.catalogReleased = true"));
        assert!(script.contains("await installAppServerPatch()"));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(script.contains("if (!state.catalogReleased) patchStatsig()"));
    }

    #[test]
    fn model_list_patch_scope_requires_local_current_provider_and_marks_stale_catalogs() {
        let result = run_model_list_scope_probe(
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": true
            }),
            r#"
const local = {hostId: "local"};
const remote = {hostId: "remote"};
const localParams = {modelProvider: "codex_model_router_v2"};
const localParamsWithoutProvider = {};
const scope = captureModelListScope("model/list", localParams, local);
const scopeWithoutProvider = captureModelListScope("model/list", localParamsWithoutProvider, local);
const remoteScope = captureModelListScope("model/list", localParams, remote);
const missingHostScope = captureModelListScope("model/list", localParams, {});
const localViewScope = captureModelListScope("model/list", localParams, null, true);
const remoteViewScope = captureModelListScope(
  "model/list", {...localParams, hostId: "remote"}, null, true
);
const wrongProviderScope = captureModelListScope(
  "model/list", {modelProvider: "openai"}, local
);
const current = modelListProjectionForScope(scope, local, localParams);
state.catalogProviderEpoch = 1;
const stale = modelListProjectionForScope(scope, local, localParams);
state.payload = {...state.payload, modelProvider: "openrouter"};
const switched = modelListProjectionForScope(scope, local, localParams);
JSON.stringify({
  local: Boolean(scope),
  localWithoutProvider: Boolean(scopeWithoutProvider),
  remote: remoteScope,
  missingHost: missingHostScope,
  localView: Boolean(localViewScope),
  remoteView: remoteViewScope,
  wrongProvider: wrongProviderScope,
  currentUsesUpstreamMetadata: current?.canonicalOnly === false,
  staleUsesCanonicalMetadata: stale?.canonicalOnly === true,
  switched: Boolean(switched),
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "local": true,
                "localWithoutProvider": true,
                "remote": null,
                "missingHost": null,
                "localView": true,
                "remoteView": null,
                "wrongProvider": null,
                "currentUsesUpstreamMetadata": true,
                "staleUsesCanonicalMetadata": true,
                "switched": false
            })
        );
    }

    fn run_model_picker_patch_core_probe(probe: &str) -> serde_json::Value {
        run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "qwen3.6",
                "catalogAvailable": true,
                "modelNames": ["qwen3.6", "deepseek-v4-flash"],
                "models": [
                    {"model": "qwen3.6", "displayName": "Qwen 3.6", "hidden": false},
                    {"model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash", "hidden": false}
                ]
            }),
            probe,
        )
    }

    fn run_catalog_payload_selection_probe(previous: Value, incoming: Value) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const previousPayload = {};\nconst incomingPayload = {};\n{}\nJSON.stringify(selectCatalogPayload(previousPayload, incomingPayload));",
            previous,
            incoming,
            catalog_payload_selection_core_script(),
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute catalog payload selection core");
            serde_json::from_str(&json_text).expect("parse catalog payload selection result")
        })
    }

    fn run_model_list_scope_probe(payload: Value, probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{ payload: {}, catalogProviderEpoch: 0 }};
const currentModelProvider = () => state.payload?.modelProvider || null;
const normalizedCatalogProvider = (value) =>
  typeof value === "string" && value.trim() ? value.trim() : null;
{}
{}
"#,
            payload,
            app_server_model_list_scope_core_script(),
            probe,
        );
        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute model list scope core");
            serde_json::from_str(&json_text).expect("parse model list scope result")
        })
    }

    fn run_model_picker_patch_core_probe_with_payload(
        payload: Value,
        probe: &str,
    ) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const payload = {{ catalogAvailable: true, ...{} }};\nconst state = {{ payload }};\n{}\n{}",
            payload,
            model_picker_patch_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute model picker patch core");
            serde_json::from_str(&json_text).expect("parse model picker patch probe result")
        })
    }

    fn run_guardian_v2_compatibility_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "{}\n{}",
            guardian_v2_compatibility_patch_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute Guardian V2 compatibility core");
            serde_json::from_str(&json_text).expect("parse Guardian V2 compatibility result")
        })
    }

    fn run_app_server_request_normalization_probe_with_payload(
        payload: Value,
        probe: &str,
    ) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const payload = {};\nconst state = {{ payload }};\n{}\n{}",
            payload,
            app_server_request_normalization_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute app-server request normalization core");
            serde_json::from_str(&json_text).expect("parse app-server request normalization result")
        })
    }

    fn run_history_lineage_hydration_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!("{}\n{}", history_lineage_hydration_core_script(), probe);

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute history lineage hydration core");
            serde_json::from_str(&json_text).expect("parse history lineage hydration result")
        })
    }

    fn run_async_history_lineage_hydration_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!("{}\n{}", history_lineage_hydration_core_script(), probe);
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start async history lineage hydration probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute history lineage hydration job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__historyLineageResult")
                .expect("read async history lineage hydration result");
            serde_json::from_str(&json_text).expect("parse async history lineage hydration result")
        })
    }

    fn run_codex_continuation_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let probe = format!(
            r#"
// Simulate the backend's authorized prepare/commit handshake for existing
// client-binding probes; the runtime itself never auto-commits a prepared job.
const runCodexContinuation = async (threadId, recoveryId, model, observedAtMs) => {{
  const started = state.startCodexContinuation(threadId, recoveryId, model, observedAtMs);
  if (!started.started) return {{ submitted: false, reason: started.reason }};
  for (let pending = 0; pending < 256; pending += 1) {{
    const job = state.readCodexContinuationJob(recoveryId);
    if (job?.status === "prepared") state.commitCodexContinuation(recoveryId);
    if (job?.status === "completed") return job;
    await Promise.resolve();
  }}
  throw new Error("The simulated authorized continuation did not finish");
}};
{probe}
"#
        );
        let script = format!(
            r#"
const state = {{}};
const verifiedProbeClient = (value) => {{
  const client = {{ hostId: "local", getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}}, ...value }};
  const original = client.__ccSwitchOriginalSendRequest || client.sendRequest?.bind(client);
  if (typeof original !== "function") return client;
  const wrapper = async (method, params, options) => {{
    rememberCodexUserTurnAction(method, params);
    return original(method, params, options);
  }};
  Object.defineProperty(wrapper, "__ccSwitchRequestHook", {{value: Object.freeze({{client, original, version: "standalone"}})}});
  client.__ccSwitchOriginalSendRequest = original;
  client.sendRequest = wrapper;
  client.__ccSwitchModelRequestPatch = "standalone";
  return client;
}};
Object.defineProperty(state, "appServerClients", {{
  set(clients) {{ this.clients = clients.map(verifiedProbeClient); }},
  get() {{ return this.clients; }},
}});
state.appServerClients = [];
const storage = {{}};
const localStorage = {{
  getItem: (key) => storage[key] || null,
  setItem: (key, value) => {{ storage[key] = value; }},
}};
const installAppServerPatch = async () => {{}};
const recordFailure = () => {{}};
const setTimeout = (callback) => globalThis.__continuationTimer ? globalThis.__continuationTimer(callback) : 1;
const clearTimeout = () => {{}};
{}
{}
{}
"#,
            app_server_module_client_discovery_core_script(),
            codex_continuation_core_script(),
            probe,
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start Codex continuation probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute Codex continuation job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__codexContinuationResult")
                .expect("read Codex continuation probe result");
            serde_json::from_str(&json_text).expect("parse Codex continuation probe result")
        })
    }

    fn run_summary_handoff_probe(probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const installAppServerPatch = async () => {{}};
const recordFailure = () => {{}};
const setTimeout = (callback) => {{ callback(); return 1; }};
const historySyncCalls = [];
const triggerLocalThreadCatalogSync = (options) => {{
  historySyncCalls.push(options);
  state.historySyncPromise ??= new Promise(() => {{}});
  return state.historySyncPromise;
}};
{}
{}
{}
"#,
            model_picker_patch_core_script(),
            summary_handoff_core_script(),
            probe
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start manual summary handoff probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute manual summary handoff job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__summaryHandoffResult")
                .expect("read manual summary handoff result");
            serde_json::from_str(&json_text).expect("parse manual summary handoff result")
        })
    }

    fn run_request_health_warning_probe(suppressed: bool, setup: &str, probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const storage = new Map();
const localStorage = {{
  getItem: (key) => storage.get(key) ?? null,
  setItem: (key, value) => storage.set(key, value),
  removeItem: (key) => storage.delete(key),
}};
const timers = new Map();
let nextTimer = 1;
const setTimeout = (callback) => {{ const id = nextTimer++; timers.set(id, callback); return id; }};
const clearTimeout = (id) => timers.delete(id);
class Element {{
  constructor(tag) {{ this.tag = tag; this.children = []; this.style = {{}}; this.attributes = {{}}; }}
  appendChild(child) {{ child.parent = this; this.children.push(child); return child; }}
  append(...children) {{ children.forEach((child) => this.appendChild(child)); }}
  replaceChildren(...children) {{ this.children = []; this.append(...children); }}
  setAttribute(name, value) {{ this.attributes[name] = String(value); }}
  getAttribute(name) {{ return this.attributes[name] ?? null; }}
  remove() {{
    if (this.parent) this.parent.children = this.parent.children.filter((child) => child !== this);
    this.parent = null;
  }}
  querySelectorAll(selector) {{
    const attribute = selector.slice(1, -1);
    return this.children.flatMap((child) => [
      ...(Object.hasOwn(child.attributes, attribute) ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }}
}}
const root = new Element("body");
const document = {{
  body: root,
  documentElement: root,
  createElement: (tag) => new Element(tag),
  getElementById: (id) => {{
    const find = (element) => element.id === id ? element : element.children.map(find).find(Boolean);
    return find(root) || null;
  }},
}};
const warning = {{ token: "pending-review", expiresAtMs: Date.now() + 60000, title: "Request paused" }};
const storageKey = "ccswitch-request-health-warnings-v1";
const containerId = "ccswitch-request-health-warning-container";
{}
{}
{}
"#,
            setup,
            request_health_warning_core_script(suppressed),
            probe
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute Request Health warning overlay");
            serde_json::from_str(&json_text).expect("parse Request Health warning overlay result")
        })
    }

    #[test]
    fn manual_summary_uses_the_runtime_bypass_discriminator() {
        let result = run_summary_handoff_probe(
            r#"
let summaryPrompt = null;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") {
    summaryPrompt = params.input[0].text;
    return { turn: { id: "summary-turn" } };
  }
  return { thread: { id: "source-thread", status: { type: "idle" }, turns: [
    { id: "summary-turn", status: "completed", items: [{ role: "assistant", text: "Handoff summary" }] },
  ] } };
} }];
void runSummarizeSession("source-thread").then((result) => {
  globalThis.__summaryHandoffResult = JSON.stringify({ result, summaryPrompt });
});
"#,
        );
        let prompt = result["summaryPrompt"]
            .as_str()
            .expect("summary turn prompt");
        assert_eq!(prompt, manual_summary_request_prompt());
        assert!(prompt.contains(MANUAL_SUMMARY_REQUEST_MARKER));
        assert!(
            prompt.contains(MANUAL_SUMMARY_REQUEST_INSTRUCTION),
            "the production summary prompt must match the Request Health bypass guard"
        );
        assert_eq!(result["result"]["summary"], "Handoff summary");
    }

    #[test]
    fn fresh_summary_handoff_does_not_invent_medium_for_models_without_an_effort() {
        let result = run_summary_handoff_probe(
            r#"
const starts = [];
const source = {
  id: "source-thread",
  projectId: "project",
  cwd: "C:\\repo",
  model: "xiaomi/mimo-v2.6-flash",
  modelProvider: "openrouter",
  status: { type: "idle" },
};
const fresh = {
  id: "fresh-thread",
  projectId: source.projectId,
  cwd: source.cwd,
  model: source.model,
  modelProvider: source.modelProvider,
  name: "Fresh MiMo",
};
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "thread/start") {
    starts.push(params);
    return { thread: fresh };
  }
  if (method === "turn/start") return { turn: { id: "ack-turn" } };
  if (method === "thread/read") {
    const threadId = params.threadId;
    return threadId === source.id
      ? { thread: source }
      : { thread: { ...fresh, turns: [{ id: "ack-turn", status: "completed" }] } };
  }
  throw new Error(`unexpected method ${method}`);
} }];
void runFreshSessionFromSummary("source-thread", "Continue this work").then((result) => {
  globalThis.__summaryHandoffResult = JSON.stringify({ result, starts, historySyncCalls });
});
"#,
        );
        assert_eq!(result["result"]["newThreadId"], "fresh-thread");
        assert_eq!(result["historySyncCalls"], json!([{ "explicit": true }]));
        assert_eq!(result["starts"][0]["model"], "xiaomi/mimo-v2.6-flash");
        assert_eq!(result["starts"][0]["modelProvider"], "openrouter");
        assert_eq!(result["starts"][0]["config"], json!({}));
    }

    #[test]
    fn fresh_summary_handoff_preserves_explicit_supported_efforts_only() {
        let result = run_summary_handoff_probe(
            r#"
const cases = [
  { id: "medium-thread", model: "model-medium", reasoningEffort: "medium" },
  { id: "high-thread", model: "model-high", reasoningEffort: "high" },
  { id: "empty-thread", model: "model-empty", reasoningEffort: "" },
  { id: "invalid-thread", model: "model-invalid", reasoningEffort: "ultra" },
];
const sources = Object.fromEntries(cases.map((item) => [item.id, {
  ...item,
  projectId: "project",
  cwd: "C:\\repo",
  modelProvider: "provider",
  status: { type: "idle" },
}]));
const freshById = new Map();
const starts = [];
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "thread/start") {
    const source = cases.find((item) => item.model === params.model);
    const fresh = {
      ...sources[source.id],
      id: `${source.id}-fresh`,
      name: "Fresh handoff",
    };
    starts.push(params);
    freshById.set(fresh.id, fresh);
    return { thread: fresh };
  }
  if (method === "turn/start") return { turn: { id: "ack-turn" } };
  if (method === "thread/read") {
    if (sources[params.threadId]) return { thread: sources[params.threadId] };
    const fresh = freshById.get(params.threadId);
    return { thread: { ...fresh, turns: [{ id: "ack-turn", status: "completed" }] } };
  }
  throw new Error(`unexpected method ${method}`);
} }];
void (async () => {
  for (const item of cases)
    await runFreshSessionFromSummary(item.id, "Continue this work");
  globalThis.__summaryHandoffResult = JSON.stringify({ starts });
})();
"#,
        );
        let configs = result["starts"]
            .as_array()
            .expect("thread/start calls")
            .iter()
            .map(|start| start["config"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            configs,
            vec![
                json!({ "model_reasoning_effort": "medium" }),
                json!({ "model_reasoning_effort": "high" }),
                json!({}),
                json!({}),
            ]
        );
    }

    #[test]
    fn request_health_warning_overlay_can_enable_after_suppressed_injection() {
        let result = run_request_health_warning_probe(
            true,
            "",
            r#"
state.syncRequestHealthWarnings([warning], false);
JSON.stringify({
  cards: document.getElementById(containerId)?.children.length || 0,
  stored: JSON.parse(localStorage.getItem(storageKey) || "[]").map((item) => item.token),
});
"#,
        );
        assert_eq!(result["cards"], 1);
        assert_eq!(result["stored"], json!(["pending-review"]));
    }

    #[test]
    fn request_health_warning_overlay_disable_clears_and_rejects_stale_updates() {
        let result = run_request_health_warning_probe(
            false,
            "",
            r#"
state.syncRequestHealthWarnings([warning], false);
const staleExpiryCallbacks = [...timers.values()];
state.syncRequestHealthWarnings([], true);
state.syncRequestHealthWarnings([warning]);
for (const callback of staleExpiryCallbacks) callback();
JSON.stringify({
  containerPresent: Boolean(document.getElementById(containerId)),
  stored: localStorage.getItem(storageKey),
  timer: state.requestHealthWarningExpiryTimer,
  scheduledTimers: timers.size,
});
"#,
        );
        assert_eq!(result["containerPresent"], false);
        assert_eq!(result["stored"], Value::Null);
        assert_eq!(result["timer"], Value::Null);
        assert_eq!(result["scheduledTimers"], 0);
    }

    #[test]
    fn request_health_warning_overlay_does_not_restore_storage_after_reenable() {
        let result = run_request_health_warning_probe(
            true,
            "localStorage.setItem(storageKey, JSON.stringify([warning]));",
            r#"
state.syncRequestHealthWarnings([], false);
JSON.stringify({
  containerPresent: Boolean(document.getElementById(containerId)),
  stored: localStorage.getItem(storageKey),
});
"#,
        );
        assert_eq!(result["containerPresent"], false);
        assert_eq!(result["stored"], Value::Null);
    }

    #[test]
    fn terminal_error_policy_renderer_and_rust_share_contract() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/terminalErrorPolicy.json"
        ))
        .expect("parse shared terminal-error fixtures");
        let cases_json = serde_json::to_string(&cases).expect("encode terminal-error fixtures");
        let result = run_codex_continuation_probe(&format!(
            r#"
const cases = {cases_json};
globalThis.__codexContinuationResult = JSON.stringify(cases.map((testCase) => {{
  const disposition = classifyCodexContinuationThread({{
    id: "exact-thread", model: "request-model",
    turns: [{{ id: "failed-turn", status: "failed", error: testCase.error }}],
  }}, "exact-thread", "request-model");
  return {{
    ready: disposition.ready,
    code: codexContinuationTerminalErrorCode(testCase.event, {{ error: testCase.error }}),
  }};
}}));
"#,
        ));
        for (case, renderer) in cases.iter().zip(result.as_array().unwrap()) {
            let backend = crate::proxy::providers::codex_terminal::terminal_error_code(
                case["event"].as_str().unwrap(),
                &json!({ "error": case["error"] }),
            );
            assert_eq!(backend, case["expectedCode"].as_str(), "{}", case["name"]);
            assert_eq!(
                renderer["code"].as_str(),
                backend,
                "renderer and backend categories disagree: {}",
                case["name"],
            );
            assert_eq!(
                renderer["ready"],
                backend.is_none(),
                "renderer and backend disagree: {}",
                case["name"],
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_requires_exact_model_before_cdp_discovery() {
        for model in ["", "  ", "unknown", " UNKNOWN "] {
            let result = submit_codex_continuation(
                "exact-thread",
                "model-binding-regression",
                model,
                1000,
                None,
                |_| panic!("invalid models must be rejected before authorization or CDP discovery"),
            )
            .await
            .expect_err("missing model must fail closed");
            assert_eq!(result, "The interrupted Codex model is required");
        }
    }

    #[test]
    fn codex_continuation_targets_only_the_exact_failed_thread_without_picker_overrides() {
        let result = run_codex_continuation_probe(
            r#"
const calls = [];
const failed = { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [{ id: "failed-turn", status: "failed", error: { message: "server overloaded" } }] };
state.appServerClients = [
  { sendRequest: async () => ({ thread: { ...failed, id: "wrong-thread" } }) },
  {
    sendRequest: async () => { throw new Error("the picker wrapper must not be called"); },
    __ccSwitchOriginalSendRequest: async (method, params) => {
      calls.push({ method, params });
      if (method === "thread/read") {
        if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
        return { thread: { ...failed, turns: [] } };
      }
      if (method === "thread/turns/list") {
        return { data: failed.turns.map((turn) => ({ ...turn, items: [], itemsView: "notLoaded" })), nextCursor: null };
      }
      if (method === "turn/start") return { turn: { id: "continue-turn" } };
      throw new Error("Unexpected recovery RPC");
    },
  },
];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, calls });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(
            result["calls"],
            json!([
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "turn/start", "params": { "threadId": "exact-thread", "input": [{ "type": "text", "text": "continue" }] } },
            ])
        );
    }

    #[tokio::test]
    async fn codex_continuation_rechecks_authorization_after_cdp_connection() {
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind simulated CDP server");
        let address = listener.local_addr().unwrap();
        let authorized = Arc::new(AtomicBool::new(true));
        let authorization_stages = Arc::new(Mutex::new(Vec::new()));
        let checked_stages = authorization_stages.clone();
        let server_authorized = authorized.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let enabled = socket.next().await.unwrap().unwrap();
            let enabled: Value = serde_json::from_str(enabled.to_text().unwrap()).unwrap();
            assert_eq!(enabled["method"], "Runtime.enable");
            server_authorized.store(false, Ordering::Release);
            socket
                .send(Message::Text(
                    json!({"id": enabled["id"], "result": {}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            match tokio::time::timeout(Duration::from_millis(250), socket.next()).await {
                Ok(Some(Ok(Message::Text(message)))) => {
                    let message: Value = serde_json::from_str(&message).unwrap();
                    message["method"].as_str().map(str::to_string)
                }
                _ => None,
            }
        });
        let result = evaluate_cdp_expression_if_authorized(
            &format!("ws://{address}"),
            "state.commitCodexContinuation('simulated-recovery')",
            &move |final_commit| {
                checked_stages.lock().unwrap().push(final_commit);
                authorized.load(Ordering::Acquire)
            },
        )
        .await
        .expect("inspect simulated authorization boundary");
        assert!(result.is_none());
        assert_eq!(server.await.unwrap(), None);
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
    }

    #[test]
    fn codex_continuation_bridge_checks_runtime_identity_before_every_operation() {
        let start = codex_continuation_bridge_script(
            "startCodexContinuation",
            "'exact-thread', 'isolated-recovery', 'request-model', 1000",
        );
        let poll =
            codex_continuation_bridge_script("readCodexContinuationJob", "'isolated-recovery'");
        let confirm =
            codex_continuation_bridge_script("confirmCodexContinuation", "'isolated-recovery'");
        let commit =
            codex_continuation_bridge_script("commitCodexContinuation", "'isolated-recovery'");
        let cancel =
            codex_continuation_bridge_script("cancelCodexContinuation", "'isolated-recovery'");
        let proxy_turns = json!([{
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "observedAtMs": 1000,
        }]);
        let collect = codex_native_usage_limit_collect_script(&proxy_turns.to_string(), None);
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let script = format!(
            r#"
const window = {{}};
const calls = [];
const operations = [() => {start}, () => {poll}, () => {confirm}, () => {commit}, () => {cancel}, () => {collect}];
const missing = operations.map((operation) => operation());
const state = {{rendererRuntimeFingerprint: 'stale-runtime'}};
for (const method of ['startCodexContinuation', 'readCodexContinuationJob', 'confirmCodexContinuation', 'commitCodexContinuation', 'cancelCodexContinuation', 'collectCodexNativeUsageLimitCandidates']) {{
  state[method] = function(...args) {{ calls.push({{method, args, bound: this === state}}); return {{accepted: true}}; }};
}}
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const stale = operations.map((operation) => operation());
const staleCalls = calls.length;
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
const current = operations.map((operation) => operation());
state.rendererRuntimeFingerprint = 'replaced-after-preparation';
const replaced = [operations[1](), operations[2](), operations[3](), operations[5]()];
const replacedCalls = calls.length;
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
const inheritedState = Object.create(state);
inheritedState.rendererRuntimeFingerprint = {runtime_fingerprint:?};
window[{MODEL_PICKER_PATCH_KEY:?}] = inheritedState;
const inherited = operations.map((operation) => operation());
JSON.stringify({{missing, stale, staleCalls, current, replaced, replacedCalls, inherited, calls}});
"#
        );
        let runtime = rquickjs::Runtime::new().expect("create bridge JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create bridge JavaScript context");
        context.with(|ctx| {
            let encoded: String = ctx.eval(script).expect("execute generated continuation bridges");
            let result: Value = serde_json::from_str(&encoded).unwrap();
            for category in ["missing", "stale", "replaced", "inherited"] {
                for unavailable in result[category].as_array().unwrap() {
                    assert_eq!(
                        unavailable,
                        &json!({
                            "started": false, "status": "unavailable",
                            "reason": "Codex compatibility layer is not ready"
                        }),
                        "{category} runtime must not invoke a continuation method"
                    );
                }
            }
            assert_eq!(result["staleCalls"], 0);
            assert_eq!(result["replacedCalls"], 6);
            assert_eq!(
                result["current"],
                json!([
                    {"accepted": true}, {"accepted": true}, {"accepted": true},
                    {"accepted": true}, {"accepted": true}, {"accepted": true}
                ])
            );
            assert_eq!(
                result["calls"],
                json!([
                    {"method": "startCodexContinuation", "args": ["exact-thread", "isolated-recovery", "request-model", 1000], "bound": true},
                    {"method": "readCodexContinuationJob", "args": ["isolated-recovery"], "bound": true},
                    {"method": "confirmCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "commitCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "cancelCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "collectCodexNativeUsageLimitCandidates", "args": [proxy_turns, null], "bound": true}
                ])
            );
        });
    }

    async fn codex_continuation_test_targets(
        responses: Vec<Value>,
    ) -> (
        Vec<CdpTarget>,
        u16,
        std::sync::Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        codex_continuation_test_targets_with_evaluations(
            responses
                .into_iter()
                .map(|value| Some(json!({"result": {"value": value}})))
                .collect(),
        )
        .await
    }

    async fn codex_continuation_test_targets_with_evaluations(
        responses: Vec<Option<Value>>,
    ) -> (
        Vec<CdpTarget>,
        u16,
        std::sync::Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind isolated continuation CDP server");
        let address = listener.local_addr().unwrap();
        let expressions = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = expressions.clone();
        let server = tokio::spawn(async move {
            let mut responses = std::collections::VecDeque::from(responses);
            while let Some(response) = responses.pop_front() {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                for method in ["Runtime.enable", "Runtime.evaluate"] {
                    let command = socket.next().await;
                    if method == "Runtime.evaluate"
                        && response.as_ref().is_some_and(|response| {
                            response
                                .get("expectAuthorizationRefusal")
                                .and_then(Value::as_bool)
                                == Some(true)
                        })
                    {
                        assert!(
                            !matches!(command, Some(Ok(Message::Text(_)))),
                            "revoked authorization must not send Runtime.evaluate"
                        );
                        break;
                    }
                    let command = command.unwrap().unwrap();
                    let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
                    assert_eq!(command["method"], method);
                    let result = if method == "Runtime.evaluate" {
                        recorded.lock().unwrap().push(
                            command["params"]["expression"]
                                .as_str()
                                .unwrap()
                                .to_string(),
                        );
                        let Some(response) = response.as_ref() else {
                            socket
                                .close(None)
                                .await
                                .expect("close simulated CDP websocket");
                            let peer_close =
                                tokio::time::timeout(Duration::from_secs(1), socket.next())
                                    .await
                                    .expect("peer must acknowledge the simulated close");
                            assert!(
                                matches!(peer_close, Some(Ok(Message::Close(_))) | None),
                                "unexpected simulated close acknowledgement: {peer_close:?}"
                            );
                            break;
                        };
                        if let Some(millis) = response
                            .get("advanceTimeMillis")
                            .and_then(Value::as_u64)
                            .filter(|millis| *millis > 0)
                        {
                            // Advance only during a scripted evaluation. Let the
                            // clock run normally while loopback I/O is pending.
                            tokio::time::pause();
                            tokio::time::advance(Duration::from_millis(millis)).await;
                            tokio::time::resume();
                        }
                        response.clone()
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    if let Some(millis) = result
                        .get("advanceAfterReplyMillis")
                        .and_then(Value::as_u64)
                    {
                        // Send the last status before expiring its job deadline.
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_millis(millis)).await;
                        tokio::time::resume();
                    }
                }
            }
        });
        let targets = ["unready-renderer", "ready-renderer"]
            .into_iter()
            .map(|id| CdpTarget {
                id: id.to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "codex://desktop".to_string(),
                web_socket_debugger_url: Some(format!("ws://{address}")),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            })
            .collect();
        (targets, address.port(), expressions, server)
    }

    #[test]
    fn codex_continuation_bridge_serializes_optional_exact_aggressive_turn() {
        let script = |expected_turn_id| {
            codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                Some("request-model"),
                1000,
                CodexContinuationIntent::Aggressive { expected_turn_id },
            )
        };

        let (unbound, _) = script(None).unwrap();
        assert!(unbound.contains(r#""startCodexContinuation""#));
        assert!(unbound.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", "request-model", 1000)"#
        ));
        let (bound, _) = script(Some(r#"failed"\turn"#)).unwrap();
        assert!(bound.contains(r#""startCodexContinuation""#));
        assert!(bound.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", "request-model", 1000, "failed\"\\turn")"#
        ));

        let too_long = "x".repeat(257);
        for turn_id in [
            "",
            " failed-turn",
            "failed-turn ",
            "failed\nturn",
            too_long.as_str(),
        ] {
            assert_eq!(
                script(Some(turn_id)).unwrap_err(),
                "An exact interrupted Codex turn id is required"
            );
        }
    }

    #[test]
    fn codex_continuation_bridge_allows_null_model_only_for_native_usage_limits() {
        let (script, recovery_id) = codex_continuation_start_script(
            "exact-thread",
            "exact-recovery",
            None,
            1000,
            CodexContinuationIntent::UsageLimit {
                expected_turn_id: "failed-turn",
                evidence: CodexRibbonEvidence::NativeUsageLimit,
            },
        )
        .unwrap();
        assert_eq!(recovery_id, r#""exact-recovery""#);
        assert!(script.contains("\"startCodexUsageLimitContinuation\""));
        assert!(script.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", null, 1000, "failed-turn", true, false)"#
        ));

        for intent in [
            CodexContinuationIntent::Aggressive {
                expected_turn_id: None,
            },
            CodexContinuationIntent::UsageLimit {
                expected_turn_id: "failed-turn",
                evidence: CodexRibbonEvidence::ProxyWithNativeModel,
            },
        ] {
            let missing_model = codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                None,
                1000,
                intent,
            );
            assert_eq!(
                missing_model.unwrap_err(),
                "The interrupted Codex model is required"
            );
            let (script, _) = codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                Some(" request-model "),
                1000,
                intent,
            )
            .unwrap();
            assert!(script.contains(r#""exact-thread", "exact-recovery", "request-model", 1000"#));
        }
    }

    #[test]
    fn only_the_exact_proxy_request_model_enables_missing_native_model_on_the_bridge() {
        let script = |expected_model, evidence| {
            codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                expected_model,
                1000,
                CodexContinuationIntent::UsageLimit {
                    expected_turn_id: "failed-turn",
                    evidence,
                },
            )
        };
        for (evidence, flags) in [
            (CodexRibbonEvidence::NativeUsageLimit, "true, false"),
            (CodexRibbonEvidence::ProxyWithNativeModel, "false, false"),
            (CodexRibbonEvidence::ProxyWithRequestModel, "false, true"),
        ] {
            let (script, _) = script(Some("router/gpt-test"), evidence).unwrap();
            assert!(script.contains(&format!(
                r#"operation.call(state, "exact-thread", "exact-recovery", "router/gpt-test", 1000, "failed-turn", {flags})"#
            )));
        }
        for model in [None, Some("unknown"), Some("https://example.invalid")] {
            assert!(script(model, CodexRibbonEvidence::ProxyWithRequestModel).is_err());
        }
    }

    #[tokio::test]
    async fn codex_usage_limit_continuation_keeps_a_deferred_turn_unsubmitted() {
        let (targets, port, _, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "usageLimitDeferred": true
            }),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-usage-limit-continuation",
            "\"isolated-recovery\"",
            &|_| panic!("a deferred turn cannot be authorized"),
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let result = result.unwrap().unwrap();
        assert!(result.usage_limit_deferred);
        assert!(!result.submitted);
        assert!(!result.mutation_attempted);
        assert!(result.turn_id.is_none());
    }

    #[tokio::test]
    async fn native_usage_limit_collection_retries_after_bridge_install() {
        let scan_id = Uuid::parse_str("82c73e1b-d347-422c-9f50-85b071b0152c").unwrap();
        let candidate = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let (targets, _, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({
                    "result": {"value": {"status": "unavailable"}}
                })),
                Some(json!({"result": {"value": null}})),
                Some(json!({
                    "result": {"value": {
                        "complete": true,
                        "candidates": [&candidate]
                    }}
                })),
            ])
            .await;
        let websocket_url = targets[0]
            .web_socket_debugger_url
            .as_deref()
            .expect("test target must expose a websocket URL");

        let snapshot =
            collect_native_usage_limit_candidates(websocket_url, "[]", Some(scan_id), &|_| true)
                .await
                .expect("bridge retry must return the recovered snapshot");
        server.abort();

        assert!(snapshot.complete);
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(
            snapshot.candidates[0],
            ObservedUsageLimitTurn::deserialize(&candidate).unwrap()
        );
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 3);
        assert!(expressions[0].contains(NATIVE_USAGE_LIMIT_COLLECT_METHOD));
        assert!(expressions[0].contains(&format!(r#"operation.call(state, [], "{scan_id}")"#)));
        assert!(expressions[1].contains("rendererRuntimeFingerprint"));
        assert!(expressions[1].contains("runPromise"));
        assert_eq!(expressions[2], expressions[0]);
    }

    #[test]
    fn native_usage_limit_collection_accepts_only_valid_observations() {
        let candidate = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let mut invalid_model = candidate.clone();
        invalid_model["model"] = json!("unknown");
        let mut invalid_time = candidate.clone();
        invalid_time["observedAtMs"] = json!(0);
        let mut invalid_id = candidate.clone();
        invalid_id["threadId"] = json!("x".repeat(257));
        let evaluation = json!({"result": {"result": {"value": {
            "complete": true,
            "candidates": [&candidate, invalid_model, invalid_time, invalid_id, {"threadId": "incomplete"}]
        }}}});
        let observations = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
        assert!(!observations.complete);
        assert_eq!(
            observations.candidates,
            vec![ObservedUsageLimitTurn::deserialize(&candidate).unwrap()]
        );
    }

    #[test]
    fn native_usage_limit_collection_distinguishes_empty_from_unavailable() {
        let evaluation = |value: Value| json!({"result": {"result": {"value": value}}});
        for complete in [true, false] {
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&evaluation(json!({
                    "complete": complete,
                    "candidates": []
                }))),
                Some(NativeUsageLimitSnapshot {
                    complete,
                    ..Default::default()
                })
            );
        }
        for unavailable in [
            Value::Null,
            json!({"status": "unavailable"}),
            json!({"candidates": []}),
        ] {
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&evaluation(unavailable)),
                None
            );
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_unready_turns() {
        let unready = json!({
            "threadId": "main-thread",
            "turnId": "failed-turn",
            "readAtMs": 1500,
        });
        let expected = UnreadyUsageLimitTurn::deserialize(&unready).unwrap();
        let evaluate = |complete: bool, unready_turns: Value| {
            native_usage_limit_candidates_from_evaluation(&json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "unreadyTurns": unready_turns,
            }}}}))
            .unwrap()
        };
        for complete in [false, true] {
            let snapshot = evaluate(complete, json!([&unready]));
            assert_eq!(snapshot.unready_turns, vec![expected.clone()]);
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);

            let malformed = json!({ "threadId": "main-thread", "turnId": " ", "readAtMs": 0 });
            let snapshot = evaluate(complete, json!([&unready, malformed]));
            assert_eq!(snapshot.unready_turns, vec![expected.clone()]);
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
        }
    }

    #[test]
    fn native_usage_limit_collection_accepts_progress_only_from_valid_partial_snapshots() {
        for (complete, progress, candidates, expected) in [
            (false, json!(true), json!([]), true),
            (true, json!(true), json!([]), false),
            (false, json!(false), json!([]), false),
            (false, json!("true"), json!([]), false),
            (
                false,
                json!(true),
                json!([{"threadId": "incomplete"}]),
                false,
            ),
        ] {
            let evaluation = json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": progress,
                "candidates": candidates,
            }}}});
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
            assert_eq!(snapshot.scan_in_progress, expected);
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_thread_conflicts_in_partial_snapshots() {
        let evaluation = |complete, conflicts: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": [{
                    "threadId": "other-thread",
                    "turnId": "failed-turn",
                    "model": "request-model",
                    "observedAtMs": 1000,
                }],
                "conflictingThreadIds": conflicts,
            }}}})
        };
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!(["shared-thread"]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.conflicting_thread_ids, vec!["shared-thread"]);
            assert_eq!(snapshot.candidates.len(), 1);
        }

        let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
            true,
            json!([
                "shared-thread",
                "",
                " padded-id",
                "x".repeat(257),
                "tab\tid",
                42
            ]),
        ))
        .unwrap();
        assert!(!snapshot.complete);
        assert_eq!(snapshot.conflicting_thread_ids, vec!["shared-thread"]);
        assert_eq!(snapshot.candidates.len(), 1);

        let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
            true,
            json!("shared-thread"),
        ))
        .unwrap();
        assert!(!snapshot.complete);
        assert!(snapshot.conflicting_thread_ids.is_empty());
        assert_eq!(snapshot.candidates.len(), 1);
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_stale_proxy_turns() {
        let stale_turn = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "observedAtMs": 1000,
        });
        let expected = ProxyUsageLimitTurn::deserialize(&stale_turn).unwrap();
        let evaluation = |complete: bool, stale_proxy_turns: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "staleProxyTurns": stale_proxy_turns,
            }}}})
        };
        for complete in [true, false] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([&stale_turn]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);
            assert_eq!(snapshot.stale_proxy_turns, vec![expected.clone()]);
        }

        let mixed_turns = json!([
            &stale_turn,
            {"threadId": "", "turnId": "failed-turn", "observedAtMs": 1000},
            {"threadId": "exact-thread", "turnId": " padded-id", "observedAtMs": 1000},
            {"threadId": "exact-thread", "turnId": "failed-turn", "observedAtMs": 0},
            {"threadId": "exact-thread", "turnId": "failed-turn"}
        ]);
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                mixed_turns.clone(),
            ))
            .unwrap();
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
            assert_eq!(snapshot.stale_proxy_turns, vec![expected.clone()]);

            let malformed = evaluation(complete, stale_turn.clone());
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&malformed),
                None
            );
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_proxy_blocker_receipts() {
        let blocked = ProxyUsageLimitTurn {
            thread_id: "blocked-thread".into(),
            turn_id: "blocked-turn".into(),
            observed_at_ms: 1000,
        };
        let parse = |complete, receipts: Value| {
            native_usage_limit_candidates_from_evaluation(&json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": [],
                "blockedProxyTurns": receipts,
            }}}}))
        };
        for complete in [true, false] {
            let result = parse(complete, json!([&blocked])).unwrap();
            assert_eq!(result.complete, complete);
            assert_eq!(result.blocked_proxy_turns, vec![blocked.clone()]);
            assert!(result.stale_proxy_turns.is_empty());
        }

        let invalid =
            json!({"threadId": "blocked-thread", "turnId": "blocked-turn", "observedAtMs": 0});
        let result = parse(true, json!([&blocked, &invalid])).unwrap();
        assert!(!result.complete);
        assert_eq!(result.blocked_proxy_turns, vec![blocked]);
        assert_eq!(parse(true, invalid), None);
    }

    #[test]
    fn native_usage_limit_collection_validates_completion_and_absence_receipts() {
        let completed = ProxyUsageLimitTurn {
            thread_id: "completed-thread".into(),
            turn_id: "completed-turn".into(),
            observed_at_ms: 1000,
        };
        let unlisted = ProxyUsageLimitTurn {
            thread_id: "unlisted-thread".into(),
            turn_id: "unlisted-turn".into(),
            observed_at_ms: 2000,
        };
        let mut snapshot = json!({
            "complete": true,
            "candidates": [],
            "completedProxyTurns": [&completed],
            "unlistedProxyTurns": [&unlisted],
        });
        let parse = |snapshot: &Value| {
            native_usage_limit_candidates_from_evaluation(
                &json!({"result": {"result": {"value": snapshot}}}),
            )
        };
        let parsed = parse(&snapshot).unwrap();
        assert!(parsed.complete);
        assert_eq!(parsed.completed_proxy_turns, vec![completed]);
        assert_eq!(parsed.unlisted_proxy_turns, vec![unlisted]);
        assert!(parsed.stale_proxy_turns.is_empty());

        snapshot["completedProxyTurns"][0]["observedAtMs"] = json!(0);
        let parsed = parse(&snapshot).unwrap();
        assert!(!parsed.complete);
        assert!(parsed.completed_proxy_turns.is_empty());

        snapshot["unlistedProxyTurns"] = json!({"threadId": "unlisted-thread"});
        assert_eq!(parse(&snapshot), None);
    }

    #[test]
    fn native_usage_limit_collection_validates_main_chat_proxy_turns() {
        let confirmed_turn = json!({
            "threadId": "main-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let expected = ObservedUsageLimitTurn::deserialize(&confirmed_turn).unwrap();
        let evaluation = |complete: bool, confirmations: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "mainChatProxyTurns": confirmations,
            }}}})
        };
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([&confirmed_turn]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);
            assert!(snapshot.candidates.is_empty());
            assert_eq!(snapshot.main_chat_proxy_turns, vec![expected.clone()]);
        }

        let mut unknown_model = confirmed_turn.clone();
        unknown_model["model"] = json!("unknown");
        let mut null_model = confirmed_turn.clone();
        null_model["model"] = Value::Null;
        let mut missing_model = confirmed_turn.clone();
        missing_model.as_object_mut().unwrap().remove("model");
        let mut invalid_id = confirmed_turn.clone();
        invalid_id["turnId"] = json!(" padded-id");
        let mut invalid_time = confirmed_turn.clone();
        invalid_time["observedAtMs"] = json!(0);
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([
                    &confirmed_turn,
                    &unknown_model,
                    &null_model,
                    &missing_model,
                    &invalid_id,
                    &invalid_time
                ]),
            ))
            .unwrap();
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
            assert_eq!(snapshot.main_chat_proxy_turns, vec![expected.clone()]);
        }

        let snapshot =
            native_usage_limit_candidates_from_evaluation(&evaluation(true, confirmed_turn))
                .unwrap();
        assert!(!snapshot.complete);
        assert!(snapshot.main_chat_proxy_turns.is_empty());
    }

    #[test]
    fn native_usage_limit_collection_keeps_every_valid_session() {
        let candidates: Vec<_> = (0..70)
            .map(|index| {
                json!({
                    "threadId": format!("thread-{index}"),
                    "turnId": format!("turn-{index}"),
                    "model": "request-model",
                    "observedAtMs": 1000,
                })
            })
            .collect();
        let last = ObservedUsageLimitTurn::deserialize(candidates.last().unwrap()).unwrap();
        for complete in [true, false] {
            let evaluation = json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": &candidates
            }}}});
            let observations = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
            assert_eq!(observations.complete, complete);
            assert_eq!(observations.candidates.len(), 70);
            assert_eq!(observations.candidates.last(), Some(&last));
        }
    }

    #[test]
    fn native_usage_limit_install_recovers_reload_and_preserves_current_full_bridge() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let recovery_runtime = format!(
            r#"(() => {{
              installations++;
              window[patchKey] = {{rendererRuntimeFingerprint: "current",
                recoveryOnly: true, {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
            }})()"#,
        );
        let install = guarded_codex_native_recovery_install_script("current", &recovery_runtime);
        context.with(|ctx| {
            let counts: Vec<u8> = ctx
                .eval(format!(
                    r#"const window = {{}};
                    const patchKey = {MODEL_PICKER_PATCH_KEY:?};
                    let installations = 0;
                    const counts = [];
                    {install};
                    counts.push(installations);
                    {install};
                    counts.push(installations);
                    delete window[patchKey];
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "current",
                      {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "current", runPromise: {{}}}};
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "stale",
                      {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
                    {install};
                    counts.push(installations);
                    counts;"#,
                ))
                .expect("run the guarded renderer install against each state");
            assert_eq!(counts, [1, 1, 2, 2, 2, 3]);
        });
    }

    #[tokio::test]
    async fn codex_continuation_tries_ready_renderer_after_client_discovery_failure() {
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({"cancelled": true, "mutationAttempted": false}),
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": true, "mutationAttempted": true,
                "turnId": "continued-turn",
                "reason": "Continuation submitted to the interrupted Codex thread"
            }),
        ])
        .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorization_stages.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await;
        server.abort();
        let result = result.unwrap().expect("a ready renderer must submit");
        assert!(
            result.submitted,
            "unready renderer must not starve a ready one"
        );
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
        assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        assert_eq!(
            diagnostics,
            vec!["target unready-renderer: Codex Desktop request client was not found"]
        );
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 9);
        assert_eq!(
            expressions
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn usage_limit_continuation_tries_ready_renderer_after_unavailable_read() {
        for during_confirmation in [false, true] {
            let mut replies = vec![json!({"started": true})];
            if during_confirmation {
                replies.extend([json!({"status": "prepared"}), json!({"started": true})]);
            }
            replies.extend([
                json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
                }),
                json!({"cancelled": true, "mutationAttempted": false}),
                json!({"started": true}),
                json!({"status": "prepared"}),
                json!({"started": true}),
                json!({"status": "confirmed"}),
                json!({"started": true}),
                json!({
                "status": "completed", "submitted": true, "mutationAttempted": true,
                "turnId": "continued-turn"
                }),
            ]);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(replies).await;
            let authorization_stages = Mutex::new(Vec::new());
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-usage-limit-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    true
                },
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().expect("a ready renderer must submit");
            assert!(result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap();
            let confirmation_calls = if during_confirmation { 2 } else { 0 };
            assert_eq!(expressions.len(), 9 + confirmation_calls);
            assert!(expressions[2 + confirmation_calls].contains("cancelCodexContinuation"));
            assert_eq!(
                expressions
                    .iter()
                    .filter(|expression| expression.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_never_falls_through_a_stop_or_uncertain_mutation() {
        for completed in [
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": true,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": true,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "AutoRecovery", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
            }),
            json!({
                "status": "completed", "submitted": false,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The user changed or stopped the Codex thread before continuation"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The interrupted Codex thread is still active"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "reason": "The usage-limited Codex turn is still active"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The latest Codex turn needs a user action"
            }),
        ] {
            let expected_mutation = completed["mutationAttempted"].as_bool().unwrap_or(false);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(vec![json!({"started": true}), completed]).await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| panic!("a stopped preparation must not authorize a mutation"),
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().expect("preserve the first stop decision");
            assert!(!result.submitted);
            assert_eq!(result.mutation_attempted, expected_mutation);
            assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn codex_continuation_preserves_uncertainty_when_runtime_is_lost_after_commit() {
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({
                "started": false, "status": "unavailable",
                "reason": "Codex compatibility layer is not ready"
            }),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|_| true,
            &mut Vec::new(),
        )
        .await;
        server.abort();
        assert!(result.unwrap_err().contains("result is uncertain"));
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 6);
        assert_eq!(
            expressions
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn codex_continuation_advances_after_precommit_transport_or_evaluation_failure() {
        for (phase, failure) in [
            ("start", None),
            (
                "start",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("poll", None),
            (
                "poll",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("confirm", None),
            (
                "confirm",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("confirmed_poll", None),
            (
                "confirmed_poll",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
        ] {
            let mut evaluations = Vec::new();
            if phase != "start" {
                evaluations.push(Some(json!({"result": {"value": {"started": true}}})));
            }
            if matches!(phase, "confirm" | "confirmed_poll") {
                evaluations.push(Some(json!({"result": {"value": {"status": "prepared"}}})));
            }
            if phase == "confirmed_poll" {
                evaluations.push(Some(json!({"result": {"value": {"started": true}}})));
            }
            let read_only_prefix_len = evaluations.len();
            evaluations.push(failure);
            evaluations.push(Some(
                json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}}),
            ));
            evaluations.extend([
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {
                    "status": "completed", "submitted": true, "mutationAttempted": true,
                    "turnId": "continued-turn",
                    "reason": "Continuation submitted to the interrupted Codex thread"
                }}})),
            ]);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets_with_evaluations(evaluations).await;
            let authorization_stages = Mutex::new(Vec::new());
            let mut diagnostics = Vec::new();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|final_commit| {
                        authorization_stages.lock().unwrap().push(final_commit);
                        true
                    },
                    &mut diagnostics,
                ),
            )
            .await;
            server.abort();
            let result = result
                .expect("a failed read-only renderer must not consume the readiness deadline")
                .expect("read-only CDP failures must advance to another renderer")
                .expect("the second renderer must be ready");
            assert!(
                result.submitted,
                "{phase} failure must not starve a ready renderer"
            );
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            assert_eq!(diagnostics.len(), 1);
            assert!(diagnostics[0].starts_with("target unready-renderer:"));
            let expressions = expressions.lock().unwrap();
            assert_eq!(expressions.len(), read_only_prefix_len + 8);
            assert_eq!(
                expressions
                    .iter()
                    .filter(|expression| expression.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_never_reuses_an_inherited_final_confirmation() {
        for inherited_statuses in [vec!["confirmed"], vec!["confirming", "confirmed"]] {
            let mut responses = vec![json!({"started": true})];
            responses.extend(
                inherited_statuses
                    .iter()
                    .map(|status| json!({"status": status})),
            );
            responses.push(json!({"cancelled": true, "mutationAttempted": false}));
            let (mut targets, port, expressions, server) =
                codex_continuation_test_targets(responses).await;
            targets.truncate(1);
            let mut diagnostics = Vec::new();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|_| panic!("an inherited final read must not authorize any mutation"),
                    &mut diagnostics,
                ),
            )
            .await
            .expect("an inherited confirmation must be refused without the preparation deadline")
            .expect("an inherited confirmation can be cancelled without mutation");
            server
                .await
                .expect("the isolated CDP fixture must complete");
            assert!(result.is_none());
            assert_eq!(diagnostics.len(), 1);
            let recorded = expressions.lock().unwrap();
            assert_eq!(recorded.len(), inherited_statuses.len() + 2);
            assert!(recorded.last().unwrap().contains("cancelCodexContinuation"));
            assert_eq!(
                recorded
                    .iter()
                    .filter(|expression| expression.contains("confirmCodexContinuation")
                        || expression.contains("commitCodexContinuation"))
                    .count(),
                0,
                "another invocation's confirmed closure must not be refreshed or sent"
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_rechecks_final_authorization_after_renderer_confirmation() {
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"expectAuthorizationRefusal": true})),
                Some(json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}})),
            ])
            .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    let recorded = expressions.lock().unwrap();
                    assert_eq!(
                        recorded.len(),
                        4,
                        "native authorization must wait for the final confirmation response"
                    );
                    assert!(recorded[2].contains("confirmCodexContinuation"));
                    assert!(recorded[3].contains("readCodexContinuationJob"));
                    // Simulate a canonical policy/provider change after the
                    // renderer's final await but before native authorization.
                    !final_commit
                },
                &mut diagnostics,
            ),
        )
        .await
        .expect("authorization refusal and cancellation must remain bounded")
        .expect("authorization refusal must not become an uncertain mutation")
        .expect("the exact prepared renderer must report the refusal");
        server
            .await
            .expect("the isolated CDP fixture must complete");
        assert!(!result.submitted);
        assert!(!result.mutation_attempted);
        assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
        assert!(result.message.contains("authorization was revoked"));
        assert!(result.usage_limit_deferred);
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        assert_eq!(diagnostics.len(), 1);
        let recorded = expressions.lock().unwrap();
        assert_eq!(recorded.len(), 5);
        assert!(recorded[4].contains("cancelCodexContinuation"));
        assert_eq!(
            recorded
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            0,
            "revoked final authorization must leave the shared sender untouched"
        );
    }

    #[tokio::test]
    async fn codex_continuation_never_advances_after_postcommit_transport_or_evaluation_failure() {
        for failure in [
            None,
            Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
        ] {
            let exception = failure.is_some();
            let (targets, port, expressions, server) =
                codex_continuation_test_targets_with_evaluations(vec![
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": {"status": "prepared"}}})),
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": {"status": "confirmed"}}})),
                    Some(json!({"result": {"value": {"started": true}}})),
                    failure,
                    Some(json!({
                        "result": {"value": {"status": "pending"}},
                        "advanceAfterReplyMillis": (CODEX_CONTINUATION_ACK_TIMEOUT
                            + Duration::from_secs(1)).as_millis(),
                    })),
                ])
                .await;
            let authorization_stages = Mutex::new(Vec::new());
            let mut diagnostics = Vec::new();
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    true
                },
                &mut diagnostics,
            )
            .await;
            let error = result.expect_err("a lost commit acknowledgement must stay uncertain");
            assert!(error.starts_with("target unready-renderer:"), "{error}");
            assert!(
                error.contains(if exception {
                    "CDP evaluation failed"
                } else {
                    "CDP websocket closed before Runtime.evaluate response"
                }),
                "{error}"
            );
            assert!(diagnostics.is_empty());
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap().clone();
            assert_eq!(expressions.len(), 7);
            assert!(expressions[4].contains("commitCodexContinuation"));
            for expression in &expressions[5..] {
                assert!(expression.contains("readCodexContinuationJob"));
                assert!(expression.contains("isolated-recovery"));
            }
            server.await.expect("reconciliation fixture must complete");
        }
    }

    #[tokio::test]
    async fn codex_continuation_reconciles_a_lost_postcommit_receipt_without_resubmitting() {
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                None,
                Some(json!({
                    "result": {"value": {
                        "status": "completed",
                        "submitted": true,
                        "mutationAttempted": true,
                        "turnId": "continued-turn"
                    }}
                })),
            ])
            .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorization_stages.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await
        .expect("a recovered post-commit receipt must not advance to another target")
        .expect("the same renderer must report its completed continuation");
        server
            .await
            .expect("the isolated CDP fixture must complete");
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
        assert!(diagnostics.is_empty());
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        let recorded = expressions.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1,
            "a recovered receipt must never invoke commit twice"
        );
        let commit_index = recorded
            .iter()
            .position(|expression| expression.contains("commitCodexContinuation"))
            .unwrap();
        let status_reads = |expressions: &[String]| {
            expressions
                .iter()
                .filter(|expression| expression.contains("readCodexContinuationJob"))
                .count()
        };
        assert_eq!(
            status_reads(&recorded[..commit_index]),
            2,
            "the renderer must report preparation and confirmation before commit"
        );
        assert_eq!(
            status_reads(&recorded[commit_index + 1..]),
            2,
            "the disconnected status read must be followed by one same-job reconciliation read"
        );
    }

    #[tokio::test]
    async fn codex_continuation_reconciles_abandoned_jobs_with_cancellation_evidence() {
        for job in [
            Value::Null,
            json!({"status": "unexpected"}),
            json!({"status": "unavailable"}),
        ] {
            for cancellation in [
                None,
                Some(json!({"cancelled": true, "mutationAttempted": false})),
                Some(json!({"cancelled": true, "notFound": true, "mutationAttempted": false})),
                Some(json!({"cancelled": false, "mutationAttempted": true, "submitted": false})),
                Some(json!({"cancelled": false, "mutationAttempted": true, "submitted": true})),
            ] {
                let attempted = cancellation
                    .as_ref()
                    .and_then(|value| value["mutationAttempted"].as_bool())
                    == Some(true);
                let already_submitted = cancellation
                    .as_ref()
                    .and_then(|value| value["submitted"].as_bool())
                    == Some(true);
                let mut evaluations = vec![
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": job}})),
                    cancellation.map(|value| json!({"result": {"value": value}})),
                ];
                if !attempted {
                    evaluations.extend([
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "prepared"}}})),
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "confirmed"}}})),
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}}})),
                    ]);
                }
                let (targets, port, expressions, server) =
                    codex_continuation_test_targets_with_evaluations(evaluations).await;
                let authorizations = Mutex::new(Vec::new());
                let mut diagnostics = Vec::new();
                let result = submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|final_commit| {
                        authorizations.lock().unwrap().push(final_commit);
                        true
                    },
                    &mut diagnostics,
                )
                .await;
                server.abort();
                let result = result.unwrap().unwrap();
                assert!(result.mutation_attempted);
                assert_eq!(result.submitted, !attempted || already_submitted);
                assert_eq!(
                    result.target_id.as_deref(),
                    Some(if attempted {
                        "unready-renderer"
                    } else {
                        "ready-renderer"
                    })
                );
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(
                    *authorizations.lock().unwrap(),
                    if attempted { vec![] } else { vec![false, true] }
                );
                assert_eq!(
                    expressions
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|script| script.contains("cancelCodexContinuation"))
                        .count(),
                    1
                );
            }
        }
    }

    #[tokio::test]
    async fn codex_continuation_reused_submitting_job_stops_but_own_commit_waits_for_confirmation()
    {
        for inherited in [
            json!({"status": "submitting"}),
            json!({"status": "pending", "mutationAttempted": true}),
        ] {
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(vec![json!({"started": true}), inherited]).await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| panic!("an inherited submission must not be authorized again"),
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().unwrap();
            assert!(result.mutation_attempted);
            assert!(!result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 2);
        }
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({"status": "submitting", "mutationAttempted": true}),
            json!({"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}),
        ])
        .await;
        let authorizations = Mutex::new(Vec::new());
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorizations.lock().unwrap().push(final_commit);
                true
            },
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let result = result.unwrap().unwrap();
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        assert_eq!(expressions.lock().unwrap().len(), 7);
    }

    async fn codex_continuation_test_pending_deadline(after_commit: bool) {
        let mut evaluations = vec![Some(json!({"result": {"value": {"started": true}}}))];
        if after_commit {
            evaluations.extend([
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
            ]);
        }
        let timeout = if after_commit {
            CODEX_CONTINUATION_ACK_TIMEOUT
        } else {
            CODEX_CONTINUATION_PREPARATION_TIMEOUT
        };
        evaluations.push(Some(json!({
            "result": {"value": {"status": "pending"}},
            "advanceAfterReplyMillis": (timeout + Duration::from_secs(1)).as_millis(),
        })));
        if !after_commit {
            evaluations.extend([
                Some(json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}}})),
            ]);
        }
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(evaluations).await;
        let authorizations = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorizations.lock().unwrap().push(final_commit);
                    true
                },
                &mut diagnostics,
            ),
        )
        .await;
        let result = result.expect("preparation deadline must remain bounded");
        if after_commit {
            assert!(result
                .unwrap_err()
                .contains("no second submission was attempted"));
            assert!(diagnostics.is_empty());
        } else {
            let result = result
                .unwrap()
                .expect("next renderer must be tried after timeout");
            assert!(result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(diagnostics.len(), 1);
        }
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        let expressions = expressions.lock().unwrap().clone();
        assert_eq!(expressions.len(), if after_commit { 6 } else { 9 });
        if after_commit {
            assert!(expressions[5].contains("readCodexContinuationJob"));
        } else {
            assert!(expressions[1].contains("readCodexContinuationJob"));
            assert!(expressions[2].contains("cancelCodexContinuation"));
            assert_eq!(expressions[3], "start-exact-continuation");
        }
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("cancelCodexContinuation"))
                .count(),
            usize::from(!after_commit)
        );
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("commitCodexContinuation"))
                .count(),
            1
        );
        assert_eq!(
            expressions
                .iter()
                .filter(|script| *script == "start-exact-continuation")
                .count(),
            if after_commit { 1 } else { 2 }
        );
        server
            .await
            .expect("pending deadline fixture must complete");
    }

    #[tokio::test]
    async fn codex_continuation_pending_preparation_is_cancelled_before_next_renderer() {
        codex_continuation_test_pending_deadline(false).await;
    }

    #[tokio::test]
    async fn codex_continuation_pending_commit_never_advances_after_deadline() {
        codex_continuation_test_pending_deadline(true).await;
    }

    #[tokio::test]
    async fn codex_continuation_waits_for_acknowledgement_after_slow_preparation() {
        let evaluation = |value, advance_time_millis| {
            Some(json!({
                "result": {"value": value},
                "advanceTimeMillis": advance_time_millis,
            }))
        };
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                evaluation(json!({"started": true}), 0),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "prepared"}), 3000),
                evaluation(json!({"started": true}), 1000),
                evaluation(json!({"status": "confirmed"}), 1000),
                evaluation(json!({"started": true}), 0),
                evaluation(
                    json!({"status": "submitting", "mutationAttempted": true}),
                    3250,
                ),
                evaluation(
                    json!({
                        "status": "completed",
                        "submitted": true,
                        "mutationAttempted": true,
                        "turnId": "exact-continued-turn",
                    }),
                    0,
                ),
            ])
            .await;
        let authorizations = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorizations.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await;
        server.abort();
        let result = result
            .unwrap()
            .expect("acknowledgement after the preparation deadline");
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("exact-continued-turn"));
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        assert!(diagnostics.is_empty());
        let expressions = expressions.lock().unwrap();
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("commitCodexContinuation"))
                .count(),
            1
        );
        assert_eq!(expressions.len(), 11);
    }

    #[tokio::test]
    async fn codex_continuation_requires_positive_refusal_or_complete_commit_acknowledgement() {
        for (acknowledgement, completion, mutation_evidence) in [
            (Value::Null, false, false),
            (json!({}), false, false),
            (json!({"started": "true"}), false, false),
            (json!({"status": "completed"}), true, false),
            (
                json!({"status": "completed", "submitted": false}),
                true,
                false,
            ),
            (
                json!({
                    "status": "completed",
                    "submitted": true,
                    "mutationAttempted": false,
                    "turnId": "continued-turn",
                }),
                true,
                false,
            ),
            (
                json!({
                    "status": "completed",
                    "submitted": true,
                    "mutationAttempted": true,
                }),
                true,
                true,
            ),
        ] {
            let mut responses = vec![
                json!({"started": true}),
                json!({"status": "prepared"}),
                json!({"started": true}),
                json!({"status": "confirmed"}),
            ];
            if completion {
                responses.push(json!({"started": true}));
            }
            responses.push(acknowledgement);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(responses).await;
            let authorizations = Mutex::new(Vec::new());
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorizations.lock().unwrap().push(final_commit);
                    true
                },
                &mut Vec::new(),
            )
            .await;
            server.abort();
            if mutation_evidence {
                let result = result
                    .unwrap()
                    .expect("explicit mutation evidence must be preserved");
                assert!(!result.submitted);
                assert!(result.mutation_attempted);
                assert!(result.turn_id.is_none());
                assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
                assert!(result.message.contains("result is uncertain"));
            } else {
                let error =
                    result.expect_err("an incomplete acknowledgement cannot prove non-mutation");
                assert!(error.contains("result is uncertain"), "{error}");
            }
            assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap();
            assert_eq!(expressions.len(), if completion { 6 } else { 5 });
            assert_eq!(
                expressions
                    .iter()
                    .filter(|script| script.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": false, "reason": "Continuation is not prepared"}),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|_| true,
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let refused = result.unwrap().unwrap();
        assert!(!refused.submitted);
        assert!(!refused.mutation_attempted);
        assert_eq!(refused.target_id.as_deref(), Some("unready-renderer"));
        assert_eq!(expressions.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn codex_ribbon_commit_defers_only_a_definitively_missing_preparation() {
        for (intent, status, mutation_attempted, expected_deferred) in [
            ("UsageLimitResume", "missingPreparation", Some(false), true),
            ("AutoRecovery", "missingPreparation", Some(false), false),
            ("UsageLimitResume", "missingPreparation", None, false),
            ("UsageLimitResume", "unavailable", None, false),
            ("UsageLimitResume", "refused", Some(false), false),
        ] {
            let mut acknowledgement = json!({"started": false, "status": status});
            if let Some(mutation_attempted) = mutation_attempted {
                acknowledgement["mutationAttempted"] = json!(mutation_attempted);
            }
            let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
                json!({"started": true}),
                json!({"status": "prepared", "intent": intent}),
                json!({"started": true}),
                json!({"status": "confirmed", "intent": intent}),
                acknowledgement,
            ])
            .await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| true,
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let refusal = result.unwrap().unwrap();
            assert!(!refusal.submitted);
            assert!(!refusal.mutation_attempted);
            assert_eq!(
                refusal.usage_limit_deferred, expected_deferred,
                "{intent} {status}"
            );
            assert_eq!(refusal.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 5);
        }
    }

    #[test]
    fn codex_continuation_ignores_retained_rpc_stubs_before_the_real_client() {
        let result = run_codex_continuation_probe(
            r#"
let proxyPropertyReads = 0;
let starts = 0;
const proxy = new Proxy({}, { get() { proxyPropertyReads += 1; return () => { throw new Error("stale RPC stub must not be called"); }; } });
state.clients = [proxy, verifiedProbeClient({
  hostId: "local",
  getCompatibleThreadSortKey() {},
  supportsPaginatedThreadHistory() {},
  sendRequest: async (method, params) => {
    if (method === "turn/start") { starts += 1; return { turn: { id: "continue-turn" } }; }
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
    throw new Error("Unexpected recovery RPC");
  },
})];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, starts, proxyPropertyReads });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["proxyPropertyReads"], 0);
    }

    #[test]
    fn codex_continuation_skips_remote_clients_and_times_out_stale_local_reads() {
        let result = run_codex_continuation_probe(
            r#"
let remoteCalls = 0;
let starts = 0;
let firstTimer = null;
globalThis.__continuationTimer = (callback) => { if (!firstTimer) firstTimer = callback; return 1; };
state.appServerClients = [
  { hostId: "remote", sendRequest: async () => { remoteCalls += 1; throw new Error("remote thread must not be used"); } },
  { sendRequest: () => new Promise(() => {}) },
  { sendRequest: async (method, params) => {
    if (method === "turn/start") { starts += 1; return { turn: { id: "continue-turn" } }; }
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
    throw new Error("Unexpected recovery RPC");
  } },
];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, starts, remoteCalls });
});
void Promise.resolve().then(() => Promise.resolve()).then(() => { firstTimer(); });
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["remoteCalls"], 0);
    }

    #[test]
    fn codex_continuation_refuses_unverified_original_marker_and_replaced_hook() {
        for replacement_after_preparation in [false, true] {
            let result = run_codex_continuation_probe(&format!(
                r#"
const replacementAfterPreparation = {replacement_after_preparation};
let starts = 0;
let reads = 0;
const request = async (method, params) => {{
  if (method === "turn/start") {{ starts += 1; return {{turn: {{id: "continued"}}}}; }}
  if (method === "thread/read") {{
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return {{thread: {{id: "exact-thread", model: "request-model", status: {{type: "idle"}}, turns: []}}}};
  }}
  if (method === "thread/turns/list") return {{data: [{{id: "failed-turn", status: "failed", items: [], itemsView: "notLoaded"}}], nextCursor: null}};
  throw new Error("Unexpected recovery RPC");
}};
state.appServerClients = [{{sendRequest: request}}];
const client = state.appServerClients[0];
if (!replacementAfterPreparation) client.sendRequest = client.__ccSwitchOriginalSendRequest;
void (async () => {{
  state.startCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now() - 1000);
  for (let n = 0; n < 256; n += 1) {{
    const job = state.readCodexContinuationJob("recovery-1");
    if (job?.status === "prepared") {{
      client.sendRequest = client.__ccSwitchOriginalSendRequest;
      state.commitCodexContinuation("recovery-1");
    }}
    if (job?.status === "completed") {{
      globalThis.__codexContinuationResult = JSON.stringify({{job, starts, reads, hookVerified: state.isCodexContinuationRequestClient(client), markers: readCodexContinuationMarkers()}});
      return;
    }}
    await Promise.resolve();
  }}
  throw new Error("The replaced-hook continuation did not finish");
}})();
"#
            ));
            assert_eq!(result["job"]["submitted"], false);
            assert_eq!(result["job"]["mutationAttempted"], false);
            assert_eq!(result["starts"], 0);
            assert_eq!(
                result["reads"],
                if replacement_after_preparation { 2 } else { 0 }
            );
            assert_eq!(result["hookVerified"], false);
            assert_eq!(result["markers"], json!({}));
        }
    }

    #[test]
    fn codex_continuation_refuses_user_cancellation_completed_turns_and_changed_models() {
        let result = run_codex_continuation_probe(
            r#"
const thread = (turn, extra = {}) => ({ id: "exact-thread", model: "request-model", turns: [{ id: "older-failure", model: "request-model", status: "failed" }, { id: "latest-turn", model: "request-model", ...turn }], ...extra });
const cases = [
  thread({ status: "completed" }),
  thread({ status: "inProgress" }),
  thread({ status: "interrupted" }),
  thread({ status: "failed", error: { codexErrorInfo: "turnAborted" } }),
  thread({ status: "failed", error: { message: "User cancelled the turn" } }),
  thread({ status: "failed" }, { model: "new-user-model" }),
  thread({ status: "failed", error: { message: "Authentication failed" } }),
  thread({ status: "failed", error: { message: "server overloaded" } }),
  thread({ status: "interrupted", error: { message: "unexpected transport EOF" } }),
];
globalThis.__codexContinuationResult = JSON.stringify(cases.map((value) => classifyCodexContinuationThread(value, "exact-thread", "request-model").ready));
"#,
        );
        assert_eq!(
            result,
            json!([false, false, false, false, false, false, false, true, true])
        );
    }

    #[test]
    fn codex_continuation_rechecks_for_a_newer_turn_before_submitting() {
        let result = run_codex_continuation_probe(
            r#"
let reads = 0;
let starts = 0;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") { starts += 1; return { turn: { id: "continued" } }; }
  if (method === "thread/read") {
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
  }
  if (method === "thread/turns/list") return { data: [{ id: reads === 1 ? "failed-turn" : "new-user-turn", model: "request-model", status: reads === 1 ? "failed" : "inProgress", items: [], itemsView: "notLoaded" }], nextCursor: null };
  throw new Error("Unexpected recovery RPC");
} }];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, reads, starts });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(
            result["result"]["reason"],
            "The latest Codex turn is inprogress"
        );
        assert_eq!(result["reads"], 2);
        assert_eq!(result["starts"], 0);
    }

    #[test]
    fn codex_continuation_does_not_replay_an_ambiguous_submission_on_another_client_or_retry() {
        let result = run_codex_continuation_probe(
            r#"
let starts = 0;
let secondClientCalls = 0;
const failed = { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [{ id: "failed-turn", model: "request-model", status: "failed" }] };
state.appServerClients = [
  { sendRequest: async (method, params) => {
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { ...failed, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: failed.turns.map((turn) => ({ ...turn, items: [], itemsView: "notLoaded" })), nextCursor: null };
    if (method === "turn/start") {
      starts += 1;
      throw new Error("connection closed after request was sent");
    }
    throw new Error("Unexpected recovery RPC");
  } },
  { sendRequest: async () => { secondClientCalls += 1; return { thread: failed }; } },
];
void (async () => {
  const first = await runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now());
  const retry = await runCodexContinuation("exact-thread", "recovery-2", "request-model", Date.now());
  globalThis.__codexContinuationResult = JSON.stringify({ first, retry, starts, secondClientCalls, markers: readCodexContinuationMarkers() });
})();
"#,
        );
        assert_eq!(result["first"]["submitted"], false);
        assert_eq!(result["first"]["mutationAttempted"], true);
        assert_eq!(result["retry"]["submitted"], false);
        assert_eq!(result["retry"]["mutationAttempted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["secondClientCalls"], 0);
        assert_eq!(
            result["markers"]["exact-thread:failed-turn"]["status"],
            "attempted"
        );
    }

    #[test]
    fn codex_continuation_recovery_id_cannot_be_rebound_to_another_thread() {
        let result = run_codex_continuation_probe(
            r#"
state.codexContinuationJobs["recovery-1"] = { status: "pending", threadId: "exact-thread" };
globalThis.__codexContinuationResult = JSON.stringify(state.startCodexContinuation("other-thread", "recovery-1", "request-model", Date.now()));
"#,
        );
        assert_eq!(result["started"], false);
        assert_eq!(
            result["reason"],
            "The recovery id belongs to a different Codex thread"
        );
    }

    #[test]
    fn codex_continuation_recovery_id_cannot_be_rebound_to_another_request() {
        let result = run_codex_continuation_probe(
            r#"
state.codexContinuationJobs["recovery-1"] = { status: "pending", threadId: "exact-thread", expectedModel: "old-model", observedAtMs: 1000 };
globalThis.__codexContinuationResult = JSON.stringify(state.startCodexContinuation("exact-thread", "recovery-1", "new-model", 2000));
"#,
        );
        assert_eq!(result["started"], false);
        assert_eq!(
            result["reason"],
            "The recovery id belongs to a different interrupted request"
        );
    }

    #[test]
    fn codex_continuation_refuses_a_newer_user_turn_even_when_it_has_already_failed() {
        let result = run_codex_continuation_probe(
            r#"
const observedAtMs = Date.now() - 1000;
let calls = 0;
state.appServerClients = [{ sendRequest: async () => {
  calls += 1;
  return { thread: { id: "exact-thread", model: "request-model", turns: [{ id: "newer-failed-turn", model: "request-model", status: "failed" }] } };
} }];
rememberCodexUserTurnAction("send-cli-request-for-host", { method: "turn/start", params: { threadId: "exact-thread" } });
// The persisted action still protects recovery after compatibility reinjection.
state.codexUserTurnActions = {};
void runCodexContinuation("exact-thread", "recovery-1", "request-model", observedAtMs).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, calls });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(result["calls"], 0);
    }

    #[test]
    fn codex_continuation_refuses_a_user_stop_while_its_thread_read_is_pending() {
        let result = run_codex_continuation_probe(
            r#"
const observedAtMs = Date.now() - 1000;
let reads = 0;
let starts = 0;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") { starts += 1; return { turn: { id: "continued" } }; }
  if (method === "thread/read") {
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    if (reads === 2) rememberCodexUserTurnAction("turn/interrupt", { threadId: "exact-thread", turnId: "failed-turn" });
    return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
  }
  if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
  throw new Error("Unexpected recovery RPC");
} }];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", observedAtMs).then((result) => {
  // Without Crypto action IDs, the observed stop cannot acquire durable confirmation.
  globalThis.__codexContinuationResult = JSON.stringify({
    result, reads, starts,
    localStopObserved: state.codexUserTurnActions?.["exact-thread"]?.method === "turn/interrupt",
    persistenceFailed: state.codexUserTurnActionPersistenceFailed === true,
  });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(
            result["result"]["reason"],
            "Codex user-action persistence is uncertain"
        );
        assert_eq!(result["localStopObserved"], true);
        assert_eq!(result["persistenceFailed"], true);
        assert_eq!(result["reads"], 2);
        assert_eq!(result["starts"], 0);
    }

    #[test]
    fn history_lineage_hydration_repairs_only_idle_conversations_with_a_changed_rollout_path() {
        let result = run_history_lineage_hydration_probe(
            r#"
const conversations = [
  {id: "idle-stale", rolloutPath: "root.jsonl", turns: []},
  {id: "running-stale", rolloutPath: "root.jsonl", turns: [{status: "inProgress"}]},
  {id: "current", rolloutPath: "active.jsonl", turns: []},
];
const manager = {
  getCachedConversations: () => conversations,
  isConversationStreaming: (id) => id === "running-stale",
  threadStore: {threadsById: new Map([
    ["idle-stale", {path: "branch.jsonl"}],
    ["running-stale", {path: "branch.jsonl"}],
    ["current", {path: "active.jsonl"}],
  ])},
};
JSON.stringify(planHistoryLineageRehydration(manager));
"#,
        );

        assert_eq!(result["repair"], json!(["idle-stale"]));
        assert_eq!(result["deferred"], json!(["running-stale"]));
    }

    #[test]
    fn history_lineage_hydration_repairs_fragmented_canonical_history_without_path_drift() {
        let result = run_history_lineage_hydration_probe(
            r#"
const fragmentedHistory = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [
      {id: "old", entries: []},
      {id: "tail", entries: []},
    ],
    entitiesByKey: {},
  },
};
const normalTail = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [{id: "tail", entries: []}],
    entitiesByKey: {},
  },
};
const activeFragmentedHistory = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [{id: "old", entries: []}, {id: "tail", entries: []}],
    entitiesByKey: {running: {status: "inProgress"}},
  },
};
const conversations = [
  {id: "fragmented", rolloutPath: "active.jsonl", turns: [], turnHistory: fragmentedHistory},
  {id: "normal-tail", rolloutPath: "active.jsonl", turns: [], turnHistory: normalTail},
  {id: "active-fragmented", rolloutPath: "active.jsonl", turns: [], turnHistory: activeFragmentedHistory},
];
const manager = {
  getCachedConversations: () => conversations,
  isConversationStreaming: () => false,
  threadStore: {threadsById: new Map([
    ["fragmented", {path: "active.jsonl"}],
    ["normal-tail", {path: "active.jsonl"}],
    ["active-fragmented", {path: "active.jsonl"}],
  ])},
};
JSON.stringify(planHistoryLineageRehydration(manager));
"#,
        );

        assert_eq!(result["repair"], json!(["fragmented"]));
        assert_eq!(result["deferred"], json!(["active-fragmented"]));
    }

    #[test]
    fn history_lineage_hydration_discards_canonical_cache_and_loads_complete_history() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "fragmented",
  cwd: "C:/workspace",
  rolloutPath: "active.jsonl",
  turns: [{status: "completed", id: "legacy-overlay"}],
  turnHistory: {
    kind: "canonical",
    history: {
      isComplete: false,
      islands: [{id: "old", entries: []}, {id: "tail", entries: []}],
      entitiesByKey: {},
    },
  },
  resumeState: "resumed",
};
let turnHistoryPresentDuringResume = null;
let completeHistoryLoads = 0;
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async () => {
    turnHistoryPresentDuringResume = conversation.turnHistory != null;
    conversation.resumeState = "resumed";
    return {status: "ready"};
  },
  getCompleteConversationTurns: async () => { completeHistoryLoads += 1; return []; },
  threadStore: {threadsById: new Map([["fragmented", {path: "active.jsonl"}]])},
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({
    outcome,
    turnHistoryPresentDuringResume,
    completeHistoryLoads,
  });
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!(["fragmented"]));
        assert_eq!(result["turnHistoryPresentDuringResume"], false);
        assert_eq!(result["completeHistoryLoads"], 1);
    }

    #[test]
    fn history_lineage_hydration_uses_codex_resume_without_evicting_the_conversation() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "idle-stale",
  cwd: "C:/workspace",
  rolloutPath: "root.jsonl",
  turns: [{status: "completed"}],
  latestCollaborationMode: {mode: "default"},
  resumeState: "resumed",
};
let resumeParams = null;
let evictionCalled = false;
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async (params) => { resumeParams = params; },
  threadStore: {
    threadsById: new Map([["idle-stale", {path: "branch.jsonl"}]]),
    removeConversationFromCache: () => { evictionCalled = true; },
  },
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({
    outcome,
    conversation,
    resumeParams,
    evictionCalled,
  });
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!(["idle-stale"]));
        assert_eq!(result["conversation"]["rolloutPath"], "branch.jsonl");
        assert_eq!(result["conversation"]["turns"], json!([]));
        assert_eq!(result["conversation"]["resumeState"], "needs_resume");
        assert_eq!(
            result["resumeParams"]["workspaceRoots"],
            json!(["C:/workspace"])
        );
        assert_eq!(result["evictionCalled"], false);
    }

    #[test]
    fn history_lineage_hydration_restores_the_cached_transcript_when_resume_fails() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "idle-stale",
  cwd: "C:/workspace",
  rolloutPath: "root.jsonl",
  turns: [{status: "completed", id: "old-turn"}],
  latestCollaborationMode: {mode: "default"},
  resumeState: "resumed",
};
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async () => { throw new Error("resume failed"); },
  threadStore: {threadsById: new Map([["idle-stale", {path: "branch.jsonl"}]])},
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({outcome, conversation});
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!([]));
        assert_eq!(result["outcome"]["failed"][0]["id"], "idle-stale");
        assert_eq!(result["conversation"]["rolloutPath"], "root.jsonl");
        assert_eq!(
            result["conversation"]["turns"],
            json!([{ "status": "completed", "id": "old-turn" }])
        );
        assert_eq!(result["conversation"]["resumeState"], "resumed");
    }

    #[test]
    fn codex_app_request_normalization_routes_resumed_threads_through_active_provider() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": "codex_model_router_v2" }),
            r#"
const directOriginal = { threadId: "thread-1", model: "gpt-5.6-sol", modelProvider: "openai" };
const wrappedOriginal = {
  method: "thread/resume",
  params: { threadId: "thread-2", model: "qwen3.8", modelProvider: "openai" },
  hostId: "local",
};
const unrelatedOriginal = { threadId: "thread-3", modelProvider: "openai" };
const direct = normalizeAppServerRequestParams("thread/resume", directOriginal);
const wrapped = normalizeAppServerRequestParams("send-cli-request-for-host", wrappedOriginal);
const unrelated = normalizeAppServerRequestParams("thread/read", unrelatedOriginal);
JSON.stringify({
  direct,
  wrapped,
  unrelated,
  directOriginal,
  wrappedOriginal,
  unrelatedIdentityPreserved: unrelated === unrelatedOriginal,
});
"#,
        );

        assert_eq!(
            result["direct"],
            json!({
                "threadId": "thread-1",
                "model": "gpt-5.6-sol",
                "modelProvider": "codex_model_router_v2"
            })
        );
        assert_eq!(
            result["wrapped"],
            json!({
                "method": "thread/resume",
                "params": {
                    "threadId": "thread-2",
                    "model": "qwen3.8",
                    "modelProvider": "codex_model_router_v2"
                },
                "hostId": "local"
            })
        );
        assert_eq!(
            result["unrelated"],
            json!({
                "threadId": "thread-3",
                "modelProvider": "openai"
            })
        );
        assert_eq!(result["directOriginal"]["modelProvider"], "openai");
        assert_eq!(
            result["wrappedOriginal"]["params"]["modelProvider"],
            "openai"
        );
        assert_eq!(result["unrelatedIdentityPreserved"], true);
    }

    #[test]
    fn codex_app_request_normalization_does_not_invent_a_resume_provider() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": null }),
            r#"
const directOriginal = { threadId: "thread-1", modelProvider: "openai" };
const direct = normalizeAppServerRequestParams("thread/resume", directOriginal);
const list = normalizeAppServerRequestParams("thread/list", { modelProviders: null, limit: 20 });
const wrappedList = normalizeAppServerRequestParams("send-cli-request-for-host", {
  method: "thread/list",
  params: { modelProviders: null, limit: 50 },
});
JSON.stringify({
  direct,
  directIdentityPreserved: direct === directOriginal,
  list,
  wrappedList,
});
"#,
        );

        assert_eq!(
            result["direct"],
            json!({
                "threadId": "thread-1",
                "modelProvider": "openai"
            })
        );
        assert_eq!(result["directIdentityPreserved"], true);
        assert_eq!(result["list"], json!({ "modelProviders": [], "limit": 20 }));
        assert_eq!(
            result["wrappedList"],
            json!({
                "method": "thread/list",
                "params": { "modelProviders": [], "limit": 50 }
            })
        );
    }

    #[test]
    fn codex_app_request_normalization_replaces_the_previous_request_wrapper() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": "codex_model_router_v2" }),
            r#"
JSON.stringify({
  v5NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "5" }),
  v6NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "6" }),
  v7NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "7" }),
  v8NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "8" }),
  v12NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "12" }),
  currentNeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "13" }),
  standaloneNeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "standalone" }),
  missingNeedsPatch: appServerRequestClientNeedsPatch({}),
  patchVersion: appServerRequestPatchVersion,
});
"#,
        );

        assert_eq!(result["v5NeedsPatch"], true);
        assert_eq!(result["v6NeedsPatch"], true);
        assert_eq!(result["v7NeedsPatch"], true);
        assert_eq!(result["v8NeedsPatch"], true);
        assert_eq!(result["v12NeedsPatch"], true);
        assert_eq!(result["currentNeedsPatch"], true);
        assert_eq!(result["standaloneNeedsPatch"], false);
        assert_eq!(result["missingNeedsPatch"], true);
        assert_eq!(result["patchVersion"], "standalone");
    }

    #[test]
    fn guardian_v2_compatibility_downgrades_only_the_rejected_request_override() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const direct = {
  threadId: "thread-1",
  config: {
    "features.guardianv2": { enabled: true, future_field: "unsupported" },
    "features.memories": true,
  },
};
const wrapped = {
  method: "thread/resume",
  params: {
    threadId: "thread-2",
    config: { features: { guardianv2: { enabled: false, future_field: 1 }, goals: true } },
  },
};
const directFallback = guardianV2FallbackRequestParams("thread/resume", direct);
const wrappedFallback = guardianV2FallbackRequestParams("send-cli-request-for-host", wrapped);
JSON.stringify({
  directValue: directFallback.config["features.guardianv2"],
  directMemories: directFallback.config["features.memories"],
  directOriginalStillObject: typeof direct.config["features.guardianv2"] === "object",
  wrappedValue: wrappedFallback.params.config.features.guardianv2,
  wrappedGoals: wrappedFallback.params.config.features.goals,
  wrappedOriginalStillObject: typeof wrapped.params.config.features.guardianv2 === "object",
  unrelatedIdentityPreserved: guardianV2FallbackRequestParams("thread/resume", {config: {"features.memories": true}}).config["features.memories"],
});
"#,
        );

        assert_eq!(result["directValue"], true);
        assert_eq!(result["directMemories"], true);
        assert_eq!(result["directOriginalStillObject"], true);
        assert_eq!(result["wrappedValue"], false);
        assert_eq!(result["wrappedGoals"], true);
        assert_eq!(result["wrappedOriginalStillObject"], true);
        assert_eq!(result["unrelatedIdentityPreserved"], true);
    }

    #[test]
    fn guardian_v2_compatibility_retries_only_the_exact_feature_schema_failure() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
JSON.stringify({
  exact: isGuardianV2FeatureTomlError({message: "failed to load configuration: data did not match any variant of untagged enum FeatureToml\nin `features.guardianv2`"}),
  otherFeature: isGuardianV2FeatureTomlError({message: "FeatureToml in `features.memories`"}),
  network: isGuardianV2FeatureTomlError({message: "connection reset"}),
});
"#,
        );

        assert_eq!(result["exact"], true);
        assert_eq!(result["otherFeature"], false);
        assert_eq!(result["network"], false);
    }

    #[test]
    fn guardian_v2_statsig_config_removes_only_the_legacy_model_whitelist_pollution() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const source = {value: {
  enabled: true,
  mode: "future",
  nested: {unknown: true},
  available_models: ["qwen3.8"],
  use_hidden_models: false,
  default_model: "qwen3.8",
}};
const patched = patchGuardianV2DynamicConfig("2553103476", source);
const unrelated = {value: {enabled: true, mode: "keep"}};
JSON.stringify({
  patchedValue: patched.value,
  sourceValue: source.value,
  unrelatedIdentity: patchGuardianV2DynamicConfig("other", unrelated) === unrelated,
});
"#,
        );

        assert_eq!(
            result["patchedValue"],
            json!({ "enabled": true, "mode": "future", "nested": { "unknown": true } })
        );
        assert_eq!(
            result["sourceValue"],
            json!({
                "enabled": true,
                "mode": "future",
                "nested": { "unknown": true },
                "available_models": ["qwen3.8"],
                "use_hidden_models": false,
                "default_model": "qwen3.8"
            })
        );
        assert_eq!(result["unrelatedIdentity"], true);
    }

    #[test]
    fn statsig_model_whitelist_fields_are_scoped_to_their_own_dynamic_config() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const model = {value: {available_models: []}};
const unrelated = {value: {enabled: true}};
const legacy = {value: {enabled: true, available_models: ["qwen3.8"], default_model: "qwen3.8", use_hidden_models: false}};
const modelPrepared = prepareStatsigDynamicConfig("107580212", model, false);
const unrelatedPrepared = prepareStatsigDynamicConfig("unrelated", unrelated, false);
const repairedPrepared = prepareStatsigDynamicConfig("unrelated", legacy, true);
JSON.stringify({
  modelPatch: modelPrepared.patchModelWhitelist,
  unrelatedPatch: unrelatedPrepared.patchModelWhitelist,
  unrelatedIdentity: unrelatedPrepared.config === unrelated,
  repairedPatch: repairedPrepared.patchModelWhitelist,
  repairedValue: repairedPrepared.config.value,
  legacyOriginalKeys: Object.keys(legacy.value).sort(),
});
"#,
        );
        assert_eq!(result["modelPatch"], true);
        assert_eq!(result["unrelatedPatch"], false);
        assert_eq!(result["unrelatedIdentity"], true);
        assert_eq!(result["repairedPatch"], false);
        assert_eq!(result["repairedValue"], json!({ "enabled": true }));
        assert_eq!(
            result["legacyOriginalKeys"],
            json!([
                "available_models",
                "default_model",
                "enabled",
                "use_hidden_models"
            ])
        );

        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("const prepared = prepareStatsigDynamicConfig"));
        assert!(
            script.contains("client.__ccSwitchStatsigPatchVersion !== rendererRuntimeFingerprint")
        );
        assert!(script.contains("client.__ccSwitchModelWhitelistPatched === true"));
    }

    #[test]
    fn model_picker_fallback_descriptor_does_not_invent_reasoning_capability() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "unknown-third-party",
                "modelNames": ["unknown-third-party"],
                "models": []
            }),
            r#"
const descriptor = descriptorFor("unknown-third-party");
JSON.stringify({
  hasDefault: Object.prototype.hasOwnProperty.call(descriptor, "defaultReasoningEffort"),
  hasEfforts: Object.prototype.hasOwnProperty.call(descriptor, "supportedReasoningEfforts"),
  efforts: descriptor.supportedReasoningEfforts,
});
"#,
        );

        assert_eq!(result["hasDefault"], false);
        // Codex's native model select reads supportedReasoningEfforts unguarded,
        // so managed rows must expose the canonical empty array. No effort level
        // is invented: the descriptor still advertises no reasoning capability.
        assert_eq!(result["hasEfforts"], true);
        assert_eq!(result["efforts"], json!([]));
    }

    #[test]
    fn model_picker_clears_stale_effort_defaults_when_provider_advertises_no_levels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "xiaomi/mimo-v2.6-flash",
                "modelNames": [
                    "xiaomi/mimo-v2.6-flash",
                    "xiaomi/mimo-v2.6-pro"
                ],
                "models": [
                    {
                        "model": "xiaomi/mimo-v2.6-flash",
                        "defaultReasoningEffort": "medium"
                    },
                    {"model": "xiaomi/mimo-v2.6-pro"}
                ]
            }),
            r#"
const models = [];
patchModelArray(models, true);
JSON.stringify(models.map((model) => ({
  model: model.model,
  hasDefault: Object.prototype.hasOwnProperty.call(model, "defaultReasoningEffort"),
  hasEfforts: Object.prototype.hasOwnProperty.call(model, "supportedReasoningEfforts"),
  efforts: model.supportedReasoningEfforts,
})));
"#,
        );

        assert_eq!(
            result,
            json!([
                {
                    "model": "xiaomi/mimo-v2.6-flash",
                    "hasDefault": false,
                    "hasEfforts": true,
                    "efforts": []
                },
                {
                    "model": "xiaomi/mimo-v2.6-pro",
                    "hasDefault": false,
                    "hasEfforts": true,
                    "efforts": []
                }
            ])
        );
    }

    #[test]
    fn model_picker_matches_renderer_rows_by_canonical_slug_and_alias() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "gpt-6.1-sol-relay",
                "modelNames": ["gpt-6.1-sol-relay"],
                "models": [{
                    "model": "gpt-6.1-sol-relay",
                    "id": "openai/gpt-6.1-sol",
                    "canonicalSlug": "openai/gpt-6.1-sol-20260929",
                    "aliases": ["gpt-6.1-sol-openrouter"],
                    "supportedReasoningEfforts": [{"reasoningEffort": "high"}],
                    "defaultReasoningEffort": "high"
                }]
            }),
            r#"
const models = [{id: "openai/gpt-6.1-sol-20260929", displayName: "GPT 6.1 Sol"}];
patchModelArray(models);
JSON.stringify({
  model: models[0].model,
  id: models[0].id,
  canonicalSlug: models[0].canonicalSlug,
  aliases: models[0].aliases,
  efforts: models[0].supportedReasoningEfforts.map((item) => item.reasoningEffort),
});
"#,
        );

        assert_eq!(result["model"], "gpt-6.1-sol-relay");
        assert_eq!(result["id"], "openai/gpt-6.1-sol");
        assert_eq!(result["canonicalSlug"], "openai/gpt-6.1-sol-20260929");
        assert_eq!(result["aliases"], json!(["gpt-6.1-sol-openrouter"]));
        assert_eq!(result["efforts"], json!(["high"]));
    }

    #[test]
    fn model_picker_normalizes_reasoning_aliases_and_deduplicates_levels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "mixed-reasoning-aliases",
                "modelNames": ["mixed-reasoning-aliases"],
                "models": [{
                    "model": "mixed-reasoning-aliases",
                    "default_reasoning_level": "unsupported",
                    "supportedReasoningLevels": [
                        {"effort": "low"},
                        {"effort": "low", "description": "duplicate"},
                        {"reasoning_effort": "high"}
                    ]
                }]
            }),
            r#"
const models = [];
patchModelArray(models, true);
JSON.stringify({
  defaultEffort: models[0].defaultReasoningEffort,
  efforts: models[0].supportedReasoningEfforts,
  levels: models[0].supportedReasoningLevels,
});
"#,
        );

        assert_eq!(result["defaultEffort"], "low");
        assert_eq!(
            result["efforts"],
            json!([
                {"reasoningEffort": "low", "description": "low"},
                {"reasoningEffort": "high", "description": "high"}
            ])
        );
        assert_eq!(
            result["levels"],
            json!([
                {"effort": "low", "description": "low"},
                {"effort": "high", "description": "high"}
            ])
        );
    }

    #[test]
    fn model_picker_restores_catalog_efforts_after_renderer_preference_filters() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["sol-relay", "luna-relay", "plain-relay"],
                "models": [
                    {
                        "model": "sol-relay",
                        "defaultReasoningEffort": "high",
                        "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"]
                    },
                    {
                        "model": "luna-relay",
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "low"}, {"reasoningEffort": "medium"},
                            {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"},
                            {"reasoningEffort": "max"}
                        ]
                    },
                    {"model": "plain-relay"}
                ]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2", "catalog.json"];
const levels = ["low", "medium", "high", "xhigh"];
const official = {model: "official", supportedReasoningEfforts: [{reasoningEffort: "high"}]};
const filtered = {
  models: [
    {model: "sol-relay", defaultReasoningEffort: "high", supportedReasoningEfforts: levels.map(reasoningEffort => ({reasoningEffort}))},
    {model: "luna-relay", supportedReasoningEfforts: levels.map(reasoningEffort => ({reasoningEffort}))},
    {model: "plain-relay", defaultReasoningEffort: "high", supportedReasoningEfforts: [{reasoningEffort: "high"}]},
    official,
  ],
  hasModelSupportingMaxReasoningEffort: false,
  hasModelSupportingUltraReasoningEffort: false,
};
filtered.defaultModel = filtered.models[0];
const before = JSON.stringify(filtered);
const restored = restoreCodexCatalogReasoningSelection(key, filtered);
JSON.stringify({
  efforts: restored.models.map(model => model.supportedReasoningEfforts.map(level => level.reasoningEffort)),
  officialUnchanged: restored.models.includes(official),
  sourceUnchanged: JSON.stringify(filtered) === before,
  defaultIdentity: restored.defaultModel === restored.models[0],
  unknownHasDefault: "defaultReasoningEffort" in restored.models[2],
  max: restored.hasModelSupportingMaxReasoningEffort,
  ultra: restored.hasModelSupportingUltraReasoningEffort,
});
"#,
        );
        assert_eq!(
            result["efforts"],
            json!([
                ["low", "medium", "high", "xhigh", "max", "ultra"],
                ["low", "medium", "high", "xhigh", "max"],
                []
            ])
        );
        assert_eq!(result["officialUnchanged"], false);
        assert_eq!(result["sourceUnchanged"], true);
        assert_eq!(result["defaultIdentity"], true);
        assert_eq!(result["unknownHasDefault"], false);
        assert_eq!(result["max"], true);
        assert_eq!(result["ultra"], true);
    }

    #[test]
    fn model_picker_post_filter_projection_is_scoped_and_never_adds_models() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay", "excluded"],
                "models": [
                    {"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]},
                    {"model": "excluded", "enabled": false, "supported_reasoning_levels": ["ultra"]}
                ]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const excluded = {model: "excluded", supportedReasoningEfforts: []};
const filtered = {models: [{model: "relay", supportedReasoningEfforts: []}, excluded]};
const remote = key.map((value) => value === "local" ? "remote" : value);
const otherProvider = key.map((value) => value === "codex_model_router_v2" ? "openai" : value);
const copilot = key.map((value) => value === "chatgpt" ? "copilot" : value);
const result = restoreCodexCatalogReasoningSelection(key, filtered);
JSON.stringify({
  remoteUnchanged: restoreCodexCatalogReasoningSelection(remote, filtered) === filtered,
  providerUnchanged: restoreCodexCatalogReasoningSelection(otherProvider, filtered) === filtered,
  authUnchanged: restoreCodexCatalogReasoningSelection(copilot, filtered) === filtered,
  otherQueryUnchanged: restoreCodexCatalogReasoningSelection(["threads", "list", ...key], filtered) === filtered,
  rawUnchanged: restoreCodexCatalogReasoningSelection(key, {data: filtered.models}).data === filtered.models,
  excludedAbsent: !result.models.includes(excluded),
  absentNotAdded: restoreCodexCatalogReasoningSelection(key, {models: []}).models.length,
  nullUnchanged: restoreCodexCatalogReasoningSelection(key, null) === null,
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "remoteUnchanged": true, "providerUnchanged": true, "authUnchanged": true,
                "otherQueryUnchanged": true,
                "rawUnchanged": true, "excludedAbsent": true, "absentNotAdded": 0,
                "nullUnchanged": true
            })
        );
    }

    #[test]
    fn model_list_projection_replaces_native_rows_with_enabled_catalog_models() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["included"],
                "models": [{"model": "included", "enabled": true}]
            }),
            r#"
const models = [
  {model: "provider-fetched-but-not-included"},
  {model: "included"},
];
patchModelArray(models, true, true);
JSON.stringify(models.map((model) => model.model));
"#,
        );
        assert_eq!(result, json!(["included"]));
    }

    #[test]
    fn model_picker_query_observers_reproject_cached_and_future_filtered_results() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]}]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const data = {data: [{model: "relay", supportedReasoningEfforts: ["high", "max", "ultra"].map(reasoningEffort => ({reasoningEffort}))}]};
const filter = (raw) => ({models: raw.data.map(model => ({
  ...model, supportedReasoningEfforts: model.supportedReasoningEfforts.filter(level => level.reasoningEffort === "high"),
}))});
let notify = () => {};
let subscriptions = 0;
let optionUpdates = 0;
const observer = {
  options: {queryKey: key, select: filter},
  setOptions(options) {
    optionUpdates += 1;
    this.options = options;
    this.result = options.select(data);
    notify({type: "observerOptionsUpdated", query, observer: this});
  },
};
const query = {queryKey: key, observers: [observer]};
const cache = {getAll: () => [query], subscribe(callback) {subscriptions += 1; notify = callback; return () => {};}};
const efforts = () => observer.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
patchCodexModelReasoningQueryCache(cache);
const cached = efforts();
const firstUpdates = optionUpdates;
patchCodexModelReasoningQueryCache(cache);
const idempotent = optionUpdates === firstUpdates;
observer.setOptions({queryKey: key, select: raw => filter(raw)});
const replacedSelector = efforts();
state.payload = {...state.payload, models: [{model: "relay", supported_reasoning_levels: ["high", "max"]}]};
patchCodexModelReasoningQueryCache(cache);
const changedCatalog = efforts();
const later = {...observer, options: {queryKey: key, select: filter}};
query.observers.push(later);
notify({type: "observerAdded", query, observer: later});
const addedObserver = later.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
observer.setOptions({queryKey: ["models", "list", "remote", "chatgpt", 100, "codex_model_router_v2"], select: filter});
const movedRemote = efforts();
state.payload = {...state.payload, modelNames: [], models: []};
patchCodexModelReasoningQueryCache(cache);
JSON.stringify({cached, idempotent, subscriptions, replacedSelector, changedCatalog, addedObserver, movedRemote});
"#,
        );
        assert_eq!(result["cached"], json!(["high", "max", "ultra"]));
        assert_eq!(result["idempotent"], true);
        assert_eq!(result["subscriptions"], 1);
        assert_eq!(result["replacedSelector"], json!(["high", "max", "ultra"]));
        assert_eq!(result["changedCatalog"], json!(["high", "max"]));
        assert_eq!(result["addedObserver"], json!(["high", "max"]));
        assert_eq!(result["movedRemote"], json!(["high"]));
    }

    #[test]
    fn model_picker_prototype_projects_first_unsubscribed_snapshots_only_for_registered_queries() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{
                    "model": "relay",
                    "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"]
                }]
            }),
            r#"
const key = ["models", "list", "local", "apikey", 100, "redacted-session-id", "codex_model_router_v2", "catalog.json"];
const allEfforts = ["low", "medium", "high", "xhigh", "max", "ultra"];
const data = {data: [{
  model: "relay",
  supportedReasoningEfforts: allEfforts.map(reasoningEffort => ({reasoningEffort})),
}]};
const before = JSON.stringify(data);
const select = (raw) => ({models: raw.data.map(model => ({
  ...model,
  supportedReasoningEfforts: model.supportedReasoningEfforts.filter(level =>
    ["low", "medium", "high", "xhigh"].includes(level.reasoningEffort)),
}))});
const query = {queryKey: key, queryHash: "same-query-hash", state: {data}};
const foreignQuery = {queryKey: [...key], queryHash: query.queryHash, state: {data}};
let cacheSubscriptions = 0;
let observerSubscriptions = 0;
const cache = {
  getAll: () => [query],
  get: hash => hash === query.queryHash ? query : undefined,
  subscribe() { cacheSubscriptions += 1; return () => {}; },
};
class Observer {
  constructor(query, options) {
    this.query = query;
    this.setOptions(options);
  }
  createResult(query, options) {
    return {data: options.select(query.state.data)};
  }
  getCurrentResult() { return this.result; }
  getCurrentQuery() { return this.query; }
  getOptimisticResult(options) {
    this.result = this.createResult(this.query, options);
    return this.result;
  }
  setOptions(options) {
    this.options = options;
    this.result = this.createResult(this.query, options);
  }
  subscribe() { observerSubscriptions += 1; return () => {}; }
}
const patched = patchCodexModelReasoningQueryObserverPrototype(Observer.prototype);
const cacheRegistered = patchCodexModelReasoningQueryCache(cache);
const options = {queryKey: key, select};
const observer = new Observer(query, options);
const current = observer.getCurrentResult();
const optimistic = observer.getOptimisticResult(options);
const foreign = new Observer(foreignQuery, options);
const foreignCurrent = foreign.getCurrentResult();
const foreignOptimistic = foreign.getOptimisticResult(options);
const efforts = result => result.data.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
JSON.stringify({
  patched,
  cacheRegistered,
  current: efforts(current),
  optimistic: efforts(optimistic),
  foreignCurrent: efforts(foreignCurrent),
  foreignOptimistic: efforts(foreignOptimistic),
  max: current.data.hasModelSupportingMaxReasoningEffort,
  ultra: current.data.hasModelSupportingUltraReasoningEffort,
  cacheSubscriptions,
  observerSubscriptions,
  noObserverArrays: !("observers" in query) && !("observers" in foreignQuery),
  rawUnchanged: JSON.stringify(data) === before,
  sameKeyAndHash: JSON.stringify(query.queryKey) === JSON.stringify(foreignQuery.queryKey) && query.queryHash === foreignQuery.queryHash,
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "patched": true,
                "cacheRegistered": true,
                "current": ["low", "medium", "high", "xhigh", "max", "ultra"],
                "optimistic": ["low", "medium", "high", "xhigh", "max", "ultra"],
                "foreignCurrent": ["low", "medium", "high", "xhigh"],
                "foreignOptimistic": ["low", "medium", "high", "xhigh"],
                "max": true,
                "ultra": true,
                "cacheSubscriptions": 1,
                "observerSubscriptions": 0,
                "noObserverArrays": true,
                "rawUnchanged": true,
                "sameKeyAndHash": true
            })
        );
    }

    #[test]
    fn model_picker_query_cache_cleanup_restores_owned_observers_before_reinjection() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max"]}]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const select = () => ({models: [{model: "relay", supportedReasoningEfforts: []}]});
const setOptions = function(options) {this.options = options; this.result = options.select();};
const getOptimisticResult = function() {};
const fetchOptimistic = function() {};
const observer = {options: {queryKey: key, select}, setOptions, getOptimisticResult, fetchOptimistic};
const query = {queryKey: key, observers: [observer]};
let unsubscribeCount = 0;
let notify = () => {};
const cache = {getAll: () => [query], subscribe(callback) {notify = callback; return () => {unsubscribeCount += 1;};}};
patchCodexModelReasoningQueryCache(cache);
const firstWrapper = observer.setOptions;
const externalOptimisticResult = function() {};
observer.getOptimisticResult = externalOptimisticResult;
state.reasoningQueryCaches.get(cache).dispose();
const restored = observer.setOptions === setOptions && observer.fetchOptimistic === fetchOptimistic && observer.options.select === select;
const externalPreserved = observer.getOptimisticResult === externalOptimisticResult;
state.reasoningQueryCaches.clear();
patchCodexModelReasoningQueryCache(cache);
const reinjected = observer.setOptions !== setOptions && observer.setOptions !== firstWrapper;
query.observers = [];
notify({type: "observerRemoved", query, observer});
const removedRestored = observer.setOptions === setOptions && observer.options.select === select;
JSON.stringify({restored, externalPreserved, reinjected, removedRestored, unsubscribeCount});
"#,
        );
        assert_eq!(
            result,
            json!({
                "restored": true, "externalPreserved": true, "reinjected": true,
                "removedRestored": true, "unsubscribeCount": 1
            })
        );
    }

    #[test]
    fn model_picker_preserves_grouped_key_display_and_provider_labels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "gpt-6-sol--ccg-7f3d2b1a",
                "modelNames": ["gpt-6-sol--ccg-7f3d2b1a"],
                "models": [{
                    "model": "gpt-6-sol--ccg-7f3d2b1a",
                    "upstreamModel": "gpt-6-sol",
                    "apiKeyGroupId": "7f3d2b1a",
                    "displayName": "GPT 6 Sol [Sublyx key]",
                    "providerName": "Sublyx"
                }]
            }),
            r#"
const models = [{model: "gpt-6-sol--ccg-7f3d2b1a", displayName: "gpt-6-sol--ccg-7f3d2b1a"}];
patchModelArray(models);
JSON.stringify({
  model: models[0].model,
  displayName: models[0].displayName,
  providerName: models[0].providerName,
});
"#,
        );

        assert_eq!(result["model"], "gpt-6-sol--ccg-7f3d2b1a");
        assert_eq!(result["displayName"], "GPT 6 Sol [Sublyx key]");
        assert_eq!(result["providerName"], "Sublyx");
    }

    /// 回归：模型解锁器不能再给 React Intl 的 formats/defaultFormats/formatters
    /// 写入 defaultModel/useHiddenModels，否则 MessageFormat 缓存会因循环引用失败并回退
    /// 为未插值的 ICU source。
    #[test]
    fn model_picker_patch_core_does_not_pollute_react_intl_objects() {
        let result = run_model_picker_patch_core_probe(
            r#"
const intl = {
  formats: {number: {compact: {notation: "compact"}}},
  defaultFormats: {date: {short: {year: "numeric"}}},
  formatters: {cache: {message: {}}},
};
const before = JSON.stringify(intl);
const changed = [intl, intl.formats, intl.defaultFormats, intl.formatters]
  .map((value) => patchModelContainer(value));
JSON.stringify({before, after: JSON.stringify(intl), changed});
"#,
        );

        assert_eq!(result["before"], result["after"]);
        assert_eq!(result["changed"], json!([false, false, false, false]));
    }

    /// 已验证的模型门仍应补齐目录、解除隐藏并设置已有的默认模型字段；同时不能
    /// 凭空向 camelCase 容器追加 snake_case 控制字段。
    #[test]
    fn model_picker_patch_core_still_unlocks_explicit_model_gate() {
        let result = run_model_picker_patch_core_probe(
            r#"
const gate = {availableModels: ["gpt-5.6-sol"], useHiddenModels: true, defaultModel: null};
const changed = patchModelContainer(gate);
JSON.stringify({
  changed,
  availableModels: gate.availableModels,
  useHiddenModels: gate.useHiddenModels,
  defaultModel: gate.defaultModel?.model,
  hasSnakeCaseFlag: Object.prototype.hasOwnProperty.call(gate, "use_hidden_models"),
});
"#,
        );

        assert_eq!(result["changed"], true);
        assert_eq!(
            result["availableModels"],
            json!(["gpt-5.6-sol", "qwen3.6", "deepseek-v4-flash"])
        );
        assert_eq!(result["useHiddenModels"], false);
        assert_eq!(result["defaultModel"], "qwen3.6");
        assert_eq!(result["hasSnakeCaseFlag"], false);
    }

    #[test]
    fn model_picker_patch_core_uses_latest_shared_catalog_payload() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "qwen3.8",
                "modelNames": ["qwen3.8"],
                "models": [{ "model": "qwen3.8", "hidden": false }]
            }),
            r#"
const first = [];
patchModelArray(first, true);
state.payload = {
  defaultModel: "deepseek-v4-flash",
  modelNames: ["deepseek-v4-flash", "deepseek-v4-vision"],
  models: [
    {model: "deepseek-v4-flash", hidden: false},
    {model: "deepseek-v4-vision", inputModalities: ["text", "image"], hidden: false},
  ],
};
const second = [];
patchModelArray(second, true);
JSON.stringify({
  first: first.map((model) => model.model),
  second: second.map((model) => model.model),
  modalities: second.find((model) => model.model === "deepseek-v4-vision")?.inputModalities,
});
"#,
        );

        assert_eq!(result["first"], json!(["qwen3.8"]));
        assert_eq!(
            result["second"],
            json!(["deepseek-v4-flash", "deepseek-v4-vision"])
        );
        assert_eq!(result["modalities"], json!(["text", "image"]));
    }

    #[test]
    fn model_picker_unlock_script_patches_renderer_whitelists() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("qwen3.6".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["qwen3.6".to_string(), "deepseek-v4-flash".to_string()],
            models: vec![json!({ "model": "qwen3.6", "hidden": false })],
        };
        let script = build_model_picker_unlock_script(&catalog);
        assert!(script.contains("qwen3.6"));
        assert!(script.contains("deepseek-v4-flash"));
        assert!(script.contains("\"catalogAvailable\":true"));
        assert!(script.contains("available_models"));
        assert!(script.contains("use_hidden_models: false"));
        assert!(script.contains("107580212"));
        assert!(script.contains("list-models-for-host"));
        assert!(script.contains("model/list"));
        assert!(script.contains("seenArrays: new Set()"));
        assert!(script.contains("patchModelContainer(result, true, projection)"));
        assert!(script.contains("patchModelContainer(nested, true, projection)"));
        assert!(script.contains("isModelListMethod(method)"));
        assert!(script.contains("await installAppServerPatch()"));
        assert!(script.contains("state.requestIds.get(requestId)"));
        assert!(script.contains("__ccSwitchCodexAppCompatibilityV9"));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
        assert!(script.contains("typeof rendererRuntimeFingerprint === \"string\""));
        assert!(script.contains("rehydrateStaleHistoryLineages(manager)"));
        assert!(
            script.contains("state.reactRequestClientPatchVersion = appServerRequestPatchVersion")
        );
        assert!(
            !script.contains("if (state.appServerPatchVersion !== appServerRequestPatchVersion)")
        );
        assert!(!script.contains(
            "if (state.reactRequestClientPatchVersion === appServerRequestPatchVersion) return"
        ));
        assert!(!script
            .contains("if (state.appServerPatchVersion === appServerRequestPatchVersion) return"));
        assert!(script.contains("2553103476"));
        assert!(script.contains("isGuardianV2FeatureTomlError(error)"));
        assert!(script.contains("guardianV2FallbackRequestParams"));
        assert!(script.contains("auth.setAuthMethod(\"chatgpt\")"));
        assert!(script.contains("state.requestHealthWarningsSuppressed"));
        assert!(script.contains("state.requestHealthWarningsSuppressed = Boolean(suppressed)"));
        assert!(script.contains("if (!state.requestHealthWarningsSuppressed) {"));
    }

    /// 验证新版历史兼容层同时恢复官方目录同步，并把 Desktop 的全量历史查询
    /// 明确投影为 `modelProviders: []`，不再受活动 Provider 桶影响。
    #[test]
    fn codex_app_compatibility_script_repairs_native_history_catalog() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("localThreadCatalog"));
        assert!(script.contains("requestStartupSync"));
        assert!(script.contains("readStatus"));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(script.contains("state.historySyncPromise = job"));
        assert!(script.contains("params?.modelProviders == null"));
        assert!(script.contains("if (params == null) return { modelProviders: [] }"));
        assert!(script.contains("modelProviders: []"));
        assert!(script.contains("getCompatibleThreadSortKey"));
        assert!(script.contains("document.getElementById(\"root\")"));
        assert!(!script.contains("document.querySelectorAll(\"*\")"));
        assert!(script.contains("module?.appServices?.localThreadCatalog"));
        assert!(script.contains(".filter((script) => script.type === \"module\")"));
        assert!(script.contains(".map(sameOriginJavascriptAssetUrl)"));
        assert!(script.contains("const url = await assetUrl(namePart)"));
        assert!(script.contains("return await import(url)"));
        assert!(!script.contains("fetch(url)"));
        assert!(!script.contains("source.matchAll("));
        assert!(!script.contains("document.querySelectorAll(\"link[href]\")"));
        assert!(!script.contains("await state.historyQueryRefreshPromise"));
        assert!(!script.contains("await state.historyLineageHydrationPromise"));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(script.contains("state.historyQueryRefreshCompleted = true"));
    }

    #[test]
    fn codex_app_compatibility_does_not_block_model_picker_on_history_refresh() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("state.historyQueryRefreshPromise = Promise.resolve()"));
        assert!(script.contains("state.historyQueryRefreshCompleted = true"));
        assert!(!script.contains("await state.historyQueryRefreshPromise"));
        assert!(!script.contains("await state.historyLineageHydrationPromise"));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(script.contains(
            "if (state.runtimeGeneration === installationGeneration && !state.interval)"
        ));
    }

    fn renderer_lifecycle_test_setup() -> &'static str {
        r#"
globalThis.__historyAttempts = 0;
globalThis.__delayedDiscovery = [];
const client = {
  hostId: "local",
  sendRequest: async () => ({data: []}),
  getCompatibleThreadSortKey() {},
  supportsPaginatedThreadHistory() {},
};
const manager = {
  requestClient: client,
  threadStore: {
    refreshRecentConversations: async () => {
      if (++globalThis.__historyAttempts === 1) throw new Error("temporary history failure");
    },
  },
};
const root = {
  childNodes: [],
  __reactContainerTest: {memoizedProps: {manager}},
};
const document = {
  scripts: [],
  body: root,
  documentElement: root,
  getElementById: id => id === "root" ? root : null,
  querySelectorAll: () => [],
};
const window = {
  dispatchEvent() {},
  addEventListener() {},
  removeEventListener() {},
};
const localStorage = {getItem: () => null, setItem() {}, removeItem() {}};
const performance = {now: () => 0, getEntriesByType: () => []};
const setInterval = callback => { globalThis.__heartbeat = callback; return 1; };
const clearInterval = () => {};
const setTimeout = callback => {
  if (globalThis.__deferDiscovery) __delayedDiscovery.push(callback);
  else callback();
  return 1;
};
const clearTimeout = () => {};
"#
    }

    #[test]
    fn stalled_native_history_rpc_does_not_block_renderer_installation() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let fingerprint = "stalled-native-history-test";
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script =
            assemble_codex_renderer_runtime_script(payload, false, true, false, fingerprint);
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
let nativeSyncCalls = 0;
const localThreadCatalog = {{
  readStatus: async () => ({{ hosts: [{{ hostId: "local", isComplete: false }}] }}),
  requestStartupSync: () => {{
    nativeSyncCalls += 1;
    return new Promise(() => {{}});
  }},
}};
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: {fingerprint:?},
  modulePromises: new Map([
    ["rpc-", Promise.resolve({{ appServices: {{ localThreadCatalog }} }})],
  ]),
}};
const installation = {script};
void installation.then(
  (result) => {{ globalThis.__installationStatus = result.status; }},
  (error) => {{ globalThis.__installationStatus = String(error); }},
);
"#
            ))
            .expect("start renderer with a stalled history RPC");
        });
        while runtime
            .execute_pending_job()
            .expect("run renderer and native history jobs")
        {}
        context.with(|ctx| {
            let installed: Option<String> = ctx.eval("globalThis.__installationStatus").unwrap();
            assert_eq!(installed.as_deref(), Some("ok"));
            assert_eq!(ctx.eval::<u32, _>("nativeSyncCalls").unwrap(), 1);
            assert!(ctx
                .eval::<bool, _>(format!(
                    "Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].historySyncPromise) && typeof globalThis.__heartbeat === 'function'"
                ))
                .unwrap());
        });
    }

    #[test]
    fn reaudit_renderer_continuation_requires_verified_request_hook() {
        for mode in ["frozen", "nonwritable", "mutable_inherited", "legacy_hook"] {
            let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
            let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
            let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
            let script = assemble_codex_renderer_runtime_script(
                payload,
                false,
                true,
                false,
                "verified-request-hook-test",
            );
            let setup = renderer_lifecycle_test_setup();
            context.with(|ctx| {
                ctx.eval::<(), _>(format!(
                    r#"
{setup}
const mode = {mode:?};
let reads = 0;
let starts = 0;
let legacyCalls = 0;
const request = async (method, params) => {{
  if (method === "turn/start") {{
    starts += 1;
    return {{ turn: {{ id: "continued-turn" }} }};
  }}
  if (method === "thread/read") {{
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return {{ thread: {{ id: "exact-thread", model: "worker", status: {{ type: "idle" }}, turns: [] }} }};
  }}
  if (method === "thread/turns/list") return {{data: [{{id: "newer-failed-turn", status: "failed", error: {{message: "Our servers are currently overloaded"}}, items: [], itemsView: "notLoaded"}}], nextCursor: null}};
  throw new Error("Unexpected recovery RPC");
}};
if (mode === "mutable_inherited") {{
  delete client.sendRequest;
  delete client.getCompatibleThreadSortKey;
  delete client.supportsPaginatedThreadHistory;
  Object.setPrototypeOf(client, {{sendRequest: request, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}}}});
}} else if (mode === "legacy_hook") {{
  // Pre-metadata releases installed a named wrapper with this transport shape.
  const original = request;
  const rememberCodexUserTurnAction = () => {{legacyCalls += 1; throw new Error("The legacy wrapper must not be stacked");}};
  const normalizeAppServerRequestParams = (_method, params) => params;
  const appServerMethod = (method) => method;
  const patchAppServerResult = (_method, result) => result;
  client.__ccSwitchOriginalSendRequest = original;
  client.__ccSwitchModelRequestPatch = "13";
  client.sendRequest = async function ccSwitchPatchedSendRequest(method, params, options) {{
    rememberCodexUserTurnAction(method, params);
    const normalizedParams = normalizeAppServerRequestParams(method, params);
    const result = await original(method, normalizedParams, options);
    return patchAppServerResult(appServerMethod(method, params), result);
  }};
}} else {{
  client.sendRequest = request;
  if (mode === "frozen") Object.freeze(client);
  else Object.defineProperty(client, "sendRequest", {{value: request, writable: false, configurable: false}});
}}
const installation = {script};
void installation.then(async () => {{
  const state = window[{MODEL_PICKER_PATCH_KEY:?}];
  const retainedBeforeProbe = state.appServerClients.includes(client);
  // A retained legacy/unpatchable client must be rejected at the mutation
  // boundary too, not only omitted by a successful discovery pass.
  if (mode === "frozen" || mode === "nonwritable") {{
    state.appServerClients.push(client);
    await client.sendRequest("turn/start", {{threadId: "exact-thread", input: [{{type:"text", text:"a newer user question"}}]}});
  }}
  globalThis.__deferDiscovery = true;
  state.startCodexContinuation("exact-thread", "old-request-recovery", "worker", Date.now() - 1000);
  for (let n = 0; n < 256; n += 1) {{
    const job = state.readCodexContinuationJob("old-request-recovery");
    if (job?.status === "prepared") state.commitCodexContinuation("old-request-recovery");
    if (job?.status === "completed") {{
      globalThis.__verifiedHookProbe = JSON.stringify({{retainedBeforeProbe, reads, starts, legacyCalls, submitted: job.submitted, mutationAttempted: job.mutationAttempted}});
      return;
    }}
    await Promise.resolve();
  }}
  throw new Error("The hook-ownership probe did not finish");
}}, error => {{globalThis.__verifiedHookProbeError = String(error);}});
"#
                ))
                .expect("start real renderer hook-ownership probe");
            });
            while runtime
                .execute_pending_job()
                .expect("run hook-ownership jobs")
            {}
            context.with(|ctx| {
                let result: Value = serde_json::from_str(
                    &ctx.eval::<String, _>("globalThis.__verifiedHookProbe || globalThis.__verifiedHookProbeError")
                        .expect("read hook-ownership probe"),
                )
                .expect("parse hook-ownership probe");
                assert_eq!(
                    result,
                    if mode == "mutable_inherited" || mode == "legacy_hook" {
                        json!({"retainedBeforeProbe": true, "reads": 3, "starts": 1, "legacyCalls": 0, "submitted": true, "mutationAttempted": true})
                    } else {
                        json!({"retainedBeforeProbe": false, "reads": 0, "starts": 1, "legacyCalls": 0, "submitted": false, "mutationAttempted": false})
                    },
                    "request-hook ownership must be authoritative for {mode} clients"
                );
            });
        }
    }

    #[test]
    fn reaudit_background_history_failure_is_handled_and_retried_without_stopping_picker() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let unhandled = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
        let rejection_count = unhandled.clone();
        runtime.set_host_promise_rejection_tracker(Some(Box::new(move |_, _, _, handled| {
            rejection_count.fetch_add(if handled { -1 } else { 1 }, Ordering::SeqCst);
        })));
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = assemble_codex_renderer_runtime_script(
            r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#,
            false,
            true,
            false,
            "reaudit-runtime",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                "{setup}\nconst installation = {script}\ninstallation.then(value => {{globalThis.__installation = value;}}, error => {{globalThis.__installationError = String(error);}});"
            ))
            .expect("start actual renderer runtime");
        });
        while runtime.execute_pending_job().expect("run renderer jobs") {}
        context.with(|ctx| {
            let status: String = ctx.eval("globalThis.__installation?.status || globalThis.__installationError").unwrap();
            assert_eq!(status, "ok");
            let first: Value = serde_json::from_str(
                &ctx.eval::<String, _>(format!(
                    "JSON.stringify({{attempts: __historyAttempts, running: Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval), failures: window[{MODEL_PICKER_PATCH_KEY:?}].failures}})"
                )).unwrap()
            ).unwrap();
            assert_eq!(first["attempts"], 1);
            assert_eq!(first["running"], true);
            assert!(first["failures"].as_array().unwrap().contains(&json!("temporary history failure")));
        });
        assert_eq!(
            unhandled.load(Ordering::SeqCst),
            0,
            "optional history work must not leave an unhandled rejection"
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].lastReactFullScanAt = 0; __heartbeat();"
            ))
            .unwrap();
        });
        while runtime.execute_pending_job().expect("run retry jobs") {}
        context.with(|ctx| {
            let retried: bool = ctx.eval(format!(
                "__historyAttempts === 2 && window[{MODEL_PICKER_PATCH_KEY:?}].historyQueryRefreshCompleted === true && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap();
            assert!(retried, "the next discovery pass must retry failed optional history work");
        });
        assert_eq!(unhandled.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn picker_scope_discovery_does_not_block_installation_or_heartbeat() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker","supported_reasoning_levels":["high","max","ultra"]}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "scoped-discovery-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
let fiber = root.__reactContainerTest;
for (let depth = 0; depth < 150; depth += 1) {{
  fiber.child = {{}};
  fiber = fiber.child;
}}
globalThis.__deferDiscovery = true;
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  modulePromises: new Map([["app-shared-", Promise.resolve({{}})]]),
}};
const installation = {script}
installation.then(() => {{ globalThis.__installationCompleted = true; }});
"#
            ))
            .expect("start renderer with paused scope discovery");
        });
        while runtime.execute_pending_job().expect("run renderer jobs") {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>("__delayedDiscovery.length > 0").unwrap());
            assert!(ctx.eval::<bool, _>(format!(
                "globalThis.__installationCompleted === true && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap(), "scope discovery must not hold installation or its heartbeat open");
            ctx.eval::<(), _>(
                "globalThis.__deferDiscovery = false; for (const resume of __delayedDiscovery.splice(0)) resume();"
            ).unwrap();
        });
        while runtime
            .execute_pending_job()
            .expect("finish scope discovery")
        {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].scopedAppServerDiscoveryPromise === null && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap());
        });
    }

    #[test]
    fn reaudit_superseded_renderer_discovery_cannot_replace_newer_request_hooks() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let old =
            assemble_codex_renderer_runtime_script(payload, false, true, false, "old-runtime");
        let new =
            assemble_codex_renderer_runtime_script(payload, false, true, false, "new-runtime");
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
root.__reactContainerTest.memoizedProps = {{
  entries: [...Array.from({{length: 1200}}, () => ({{}})), manager],
}};
globalThis.__deferDiscovery = true;
const oldInstallation = {old}
oldInstallation.then(() => {{ globalThis.__oldCompleted = true; }});
"#
            ))
            .expect("start old runtime with paused discovery");
        });
        while runtime.execute_pending_job().expect("run old runtime jobs") {}
        context.with(|ctx| {
            assert!(ctx
                .eval::<bool, _>("__delayedDiscovery.length > 0 && !globalThis.__oldCompleted")
                .unwrap());
            ctx.eval::<(), _>(format!(
                "globalThis.__deferDiscovery = false;\nconst newInstallation = {new}\nnewInstallation.then(() => {{ globalThis.__newCompleted = true; }});"
            ))
            .expect("install replacement runtime");
        });
        while runtime.execute_pending_job().expect("run new runtime jobs") {}
        context.with(|ctx| {
            assert!(ctx
                .eval::<bool, _>(
                    "globalThis.__newCompleted === true && client.__ccSwitchModelRequestPatch === 'new-runtime'"
                )
                .unwrap());
            ctx.eval::<(), _>("for (const resume of __delayedDiscovery.splice(0)) resume();")
                .unwrap();
        });
        while runtime
            .execute_pending_job()
            .expect("resume old runtime jobs")
        {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>("globalThis.__oldCompleted === true").unwrap());
            let fingerprint: String = ctx.eval("client.__ccSwitchModelRequestPatch").unwrap();
            assert_eq!(
                fingerprint, "new-runtime",
                "a superseded async discovery must not reinstall its captured request hooks"
            );
            let running: bool = ctx.eval(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].rendererRuntimeFingerprint === 'new-runtime' && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap();
            assert!(running);
            ctx.eval::<(), _>(format!(
                "const duplicateInstallation = {new}\nduplicateInstallation.then(() => client.sendRequest('model/list', {{}})).then(result => {{ globalThis.__duplicateModels = result.data.map(model => model.model); }});"
            )).expect("repeat the current runtime installation");
        });
        while runtime
            .execute_pending_job()
            .expect("run duplicate runtime jobs")
        {}
        context.with(|ctx| {
            let models: String = ctx
                .eval("JSON.stringify(globalThis.__duplicateModels)")
                .unwrap();
            assert_eq!(
                models, r#"["worker"]"#,
                "same-fingerprint reinjection must retain working request hooks"
            );
        });
    }

    /// The renderer heartbeat must not synchronously walk every DOM node and the
    /// complete React object graph. New app-server clients are discovered from
    /// the cached module on every heartbeat; React traversal is an incremental,
    /// idle-time fallback with one in-flight job and an observer-backed dirty set.
    #[test]
    fn codex_app_compatibility_heartbeat_does_not_repeat_full_react_scan() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
        assert!(script.contains("refreshCodexScopedAppServerClients("));
        assert!(script.contains("const patchedCaches = new Set()"));
        assert!(script.contains("patchCodexModelReasoningQueryCacheOnce(cache, patchedCaches)"));
        assert!(script.contains("clearInterval(state.interval)"));
        assert!(script.contains("const patchAppServerModuleClients"));
        assert!(script.contains("state.reactDiscoveryPromise"));
        assert!(script.contains("requestIdleCallback"));
        assert!(script.contains("const sliceDeadline = monotonicNow() + 4"));
        assert!(script.contains("sliceCount < 800"));
        assert!(script.contains("state.lastReactFullScanAt || 0) >= 30000"));
        assert!(script.contains("state.lastReactIncrementalScanAt || 0) >= 5000"));
        assert!(script.contains("new MutationObserver"));
        assert!(
            script.contains("modulePatched = patchAppServerModuleClients(module, patchedCaches)")
        );
        assert!(script.contains("patchCodexModelReasoningQueryClient(value, patchedCaches)"));
        assert!(script.contains("state.scopedAppServerScopeCandidates = new Set()"));
        assert!(script.contains("state.scopedAppServerRegistryClasses = []"));
        assert!(script.contains("state.scopedAppServerRegistryInstances = new Set()"));
        assert!(script.contains("for (const cache of state.reasoningQueryCaches?.keys() || [])"));
        assert!(script.contains("state.reactInitialDiscoveryCompleted = false"));
        assert!(script.contains("for (const cache of reasoningQueryCachesToRebind)"));
        assert!(script.contains("if (typeof entry?.dispose !== \"function\") continue"));
        assert!(!script.contains("document.querySelectorAll(\"*\")"));
        assert!(
            !script.contains("if (state.appServerPatchVersion !== appServerRequestPatchVersion)")
        );
        assert!(!script.contains("patched += patchReactAppServerClients();"));
        assert!(!script.contains(
            "if (state.historyQueryRefreshCompleted) patched += patchReactAppServerClients()"
        ));
    }

    #[test]
    fn fallback_query_client_discovery_reprojects_retained_caches_without_rpc_getters() {
        let discovery_core = app_server_module_client_discovery_core_script();
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]}]
            }),
            &format!(
                r#"
const patchRequestClient = () => false;
const recordFailure = (error) => {{ throw error; }};
{discovery_core}
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const observer = {{
  options: {{queryKey: key, select: () => ({{models: [{{model: "relay", supportedReasoningEfforts: []}}]}})}},
  setOptions(options) {{ this.options = options; this.result = options.select(); }},
}};
const cache = {{getAll: () => [{{queryKey: key, observers: [observer]}}], subscribe: () => () => {{}}}};
class QueryClient {{ getQueryCache() {{ return cache; }} getQueryData() {{}} setQueryData() {{}} }}
let propertyReads = 0;
const rpc = new Proxy({{}}, {{get() {{ propertyReads += 1; return () => {{}}; }}}});
const getter = {{get getQueryCache() {{ propertyReads += 1; throw new Error("must not read getter"); }}}};
patchAppServerModuleClients({{queryClient: new QueryClient(), rpc, getter}});
const efforts = () => observer.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
const first = efforts();
state.payload = {{...state.payload, models: [{{model: "relay", supported_reasoning_levels: ["high", "max"]}}]}};
for (const retained of state.reasoningQueryCaches.keys()) patchCodexModelReasoningQueryCache(retained);
JSON.stringify({{first, refreshed: efforts(), caches: state.reasoningQueryCaches.size, propertyReads}});
"#
            ),
        );
        assert_eq!(
            result,
            json!({
                "first": ["high", "max", "ultra"],
                "refreshed": ["high", "max"],
                "caches": 1,
                "propertyReads": 0
            })
        );
    }

    #[test]
    fn app_server_module_discovery_patches_a_replaced_signal_client() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
const patchRequestClient = (client) => {{
  if (!client || typeof client.sendRequest !== "function") return false;
  patched.push(client.id);
  return true;
}};
{}
let current = {{ id: "first", sendRequest() {{}}, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}} }};
const module = {{ signal: {{ get: () => current }} }};
const firstCount = patchAppServerModuleClients(module);
const firstClient = current;
const firstOwnerBeforeReplacement = codexAppServerClientHasCurrentOwner(firstClient);
current = {{ id: "second", sendRequest() {{}}, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}} }};
const firstOwnerAfterReplacement = codexAppServerClientHasCurrentOwner(firstClient);
const secondCount = patchAppServerModuleClients(module);
JSON.stringify({{ firstCount, secondCount, patched, firstOwnerBeforeReplacement, firstOwnerAfterReplacement, retained: state.appServerClients.map(client => client.id) }});
"#,
            app_server_module_client_discovery_core_script()
        );

        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute module discovery core");
            let result: Value =
                serde_json::from_str(&json_text).expect("parse module discovery result");
            assert_eq!(result["firstCount"], 1);
            assert_eq!(result["secondCount"], 1);
            assert_eq!(result["patched"], json!(["first", "second"]));
            assert_eq!(result["firstOwnerBeforeReplacement"], true);
            assert_eq!(result["firstOwnerAfterReplacement"], false);
            assert_eq!(result["retained"], json!(["second"]));
        });
    }

    #[test]
    fn app_server_module_discovery_does_not_invoke_rpc_proxy_properties() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
let propertyReads = 0;
let patched = 0;
const patchRequestClient = () => {{ patched += 1; return true; }};
{}
const rpc = new Proxy({{}}, {{ get() {{ propertyReads += 1; return () => {{ throw new Error("an arbitrary RPC must not be called"); }}; }} }});
const count = patchAppServerModuleClients({{ rpc, map: new Map() }});
JSON.stringify({{ count, patched, propertyReads, client: looksLikeAppServerRequestClient(rpc) }});
"#,
            app_server_module_client_discovery_core_script()
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute RPC exclusion probe");
            let result: Value = serde_json::from_str(&result).expect("parse RPC exclusion result");
            assert_eq!(
                result,
                json!({ "count": 0, "patched": 0, "propertyReads": 0, "client": false })
            );
        });
    }

    #[test]
    fn webpack_discovery_retains_initialized_app_server_registry_candidates() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const recordFailure = () => {{}};
const patchCodexModelReasoningQueryObserverPrototype = () => {{}};
{}
{}
class AppServerRegistry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
const runtime = () => {{}};
runtime.c = {{
  registry: {{ exports: {{ AppServerRegistry }} }}
}};
const result = codexInitializedWebpackPickerCandidates([{{ __webpack_require__: runtime }}]);
JSON.stringify({{ registryCount: result.registries.length, registry: result.registries[0] === AppServerRegistry }});
"#,
            app_server_module_client_discovery_core_script(),
            include_str!("resources/codex_desktop/webpack_discovery.js")
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute webpack registry discovery probe");
            let result: Value =
                serde_json::from_str(&json_text).expect("parse webpack registry result");
            assert_eq!(result, json!({ "registryCount": 1, "registry": true }));
        });
    }

    #[test]
    fn app_server_module_discovery_finds_deep_scoped_local_clients_and_observes_replacement() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
let registryMutations = 0;
let queryClientReads = 0;
let scopeScans = 0;
let rootIdentityReads = 0;
const patchRequestClient = (client) => {{ patched.push(client.id); return true; }};
const monotonicNow = () => 1;
const yieldReactDiscovery = async () => {{ scopeScans += 1; }};
const recordFailure = (error) => {{ throw error; }};
const document = {{ getElementById(id) {{ rootIdentityReads += 1; return id === "root" ? root : null; }} }};
class Client {{
  constructor(id) {{ this.id = id; this.hostId = "local"; }}
  sendRequest() {{}}
  getCompatibleThreadSortKey() {{}}
  supportsPaginatedThreadHistory() {{}}
}}
let manager = {{ requestClient: new Client("first") }};
const scope = {{ chain: {{}}, node: {{}}, get queryClient() {{ queryClientReads += 1; return {{}}; }}, get: () => manager, set() {{}}, watch() {{}} }};
const current = {{}};
let leaf = current;
for (let index = 0; index < 150; index += 1) {{ leaf.child = {{}}; leaf = leaf.child; }}
// Current Fiber bindings are own-data fields, never arbitrary accessors.
// One yielded deep traversal distinguishes discovery from cheap exact-root
// and retained-provenance checks on the subsequent stable-root fast paths.
leaf.memoizedState = {{ memoizedState: {{ current: scope }} }};
const root = {{ childNodes: [], __reactContainerTest: {{ stateNode: {{ current }} }} }};
const window = {{ __codexRoot: {{ _internalRoot: {{ current }} }} }};
class Registry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getDefault() {{}}
  getImplForHostId() {{}}
}}
class UntrustedRegistry {{
  constructor(scope) {{ registryMutations += 1; this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getDefault() {{}}
  getImplForHostId() {{}}
}}
{}
void (async () => {{
  const module = {{ minifiedExport: Registry, unrelatedFactory: UntrustedRegistry }};
  const firstCount = await patchCodexScopedAppServerClients(module);
  manager = {{ requestClient: new Client("second") }};
  const secondCount = await patchCodexScopedAppServerClients(module);
  manager = {{ requestClient: {{ ...new Client("remote"), hostId: "remote" }} }};
  const remoteCount = await patchCodexScopedAppServerClients(module);
  globalThis.__scopedClientDiscoveryResult = JSON.stringify({{ firstCount, secondCount, remoteCount, patched, registryMutations, scopeScans, rootIdentityReads, queryClientReads }});
}})();
"#,
            app_server_module_client_discovery_core_script()
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start scoped discovery probe")
        });
        while runtime
            .execute_pending_job()
            .expect("execute scoped discovery job")
        {}
        context.with(|ctx| {
            let result: String = ctx.eval("globalThis.__scopedClientDiscoveryResult").expect("read scoped discovery result");
            let result: Value = serde_json::from_str(&result).expect("parse scoped discovery result");
            // The initial traversal revalidates its exact root at publication.
            // Subsequent legacy passes reuse that inventory without another walk.
            assert_eq!(result, json!({ "firstCount": 1, "secondCount": 1, "remoteCount": 0, "patched": ["first", "second"], "registryMutations": 0, "scopeScans": 1, "rootIdentityReads": 4, "queryClientReads": 3 }));
        });
    }

    #[test]
    fn app_server_scoped_discovery_uses_runtime_registry_instances_without_optional_methods() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
let queryClientReads = 0;
const patchRequestClient = (client) => {{ patched.push(client.id); return true; }};
const monotonicNow = () => 1;
const yieldReactDiscovery = async () => {{}};
const recordFailure = (error) => {{ throw error; }};
const document = {{ getElementById() {{ return null; }} }};
class Client {{
  constructor(id) {{ this.id = id; this.hostId = "local"; }}
  sendRequest() {{}}
  getCompatibleThreadSortKey() {{}}
  supportsPaginatedThreadHistory() {{}}
}}
const manager = {{ requestClient: new Client("runtime-instance") }};
const scope = {{ chain: {{}}, node: {{}}, get queryClient() {{ queryClientReads += 1; return {{}}; }}, get: () => manager, set() {{}}, watch() {{}} }};
class RuntimeRegistry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getImplForHostId(host) {{ return this.scope.get(host); }}
}}
const current = {{ memoizedProps: {{ appServerRegistry: new RuntimeRegistry(scope) }} }};
const window = {{ __codexRoot: {{ _internalRoot: {{ current }} }} }};
const module = {{}};
{}
void (async () => {{
  const count = await patchCodexScopedAppServerClients(module);
  globalThis.__runtimeRegistryResult = JSON.stringify({{ count, patched, queryClientReads }});
}})();
"#,
            app_server_module_client_discovery_core_script()
        );
        context
            .with(|ctx| ctx.eval::<(), _>(script))
            .expect("start runtime registry discovery probe");
        while runtime
            .execute_pending_job()
            .expect("execute runtime registry discovery job")
        {}
        context.with(|ctx| {
            let result: String = ctx
                .eval("globalThis.__runtimeRegistryResult")
                .expect("read runtime registry discovery result");
            let result: Value =
                serde_json::from_str(&result).expect("parse runtime registry result");
            assert_eq!(
                result,
                json!({ "count": 1, "patched": ["runtime-instance"], "queryClientReads": 1 })
            );
        });
    }

    #[test]
    fn renderer_discovery_uses_app_server_manager_hooks_chunk() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "app-server-manager-hooks-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"
{setup}
const scope = {{
  chain: {{}}, node: {{}}, queryClient: {{
    getQueryCache() {{ return {{ getAll: () => [] }}; }},
    getQueryData() {{}}, setQueryData() {{}},
  }},
  get(key) {{ return key === "local" ? manager : []; }},
  set() {{}}, watch() {{}},
}};
root.__reactContainerTest.memoizedProps.scope = scope;
class AppServerRegistry {{
  scope;
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
// Model initialized imports owned by this exact current runtime. A mismatched
// fingerprint must still invalidate them (covered by reinjection tests).
document.baseURI = "https://codex.test/index.html";
document.scripts = [
  {{src: "https://codex.test/assets/app-shared-fixture.js", type: "module"}},
  {{src: "https://codex.test/assets/app-server-manager-hooks-fixture.js", type: "module"}},
];
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: "app-server-manager-hooks-test",
  modulePromises: new Map([
    ["app-shared-", Promise.resolve({{}})],
    ["app-server-manager-hooks-", Promise.resolve({{AppServerRegistry}})],
  ]),
}};
const installation = {script};
installation.then(value => {{ globalThis.__fallbackInstallation = value; }}, error => {{ globalThis.__fallbackInstallationError = String(error); }});
"#
            ))
            .expect("start app-server-manager-hooks probe");
        });
        while runtime
            .execute_pending_job()
            .expect("run app-server-manager-hooks jobs")
        {}
        context.with(|ctx| {
            let result: Value = serde_json::from_str(
                &ctx
                    .eval::<String, _>(format!(
                        r#"JSON.stringify({{
                          status: globalThis.__fallbackInstallation?.status || null,
                          error: globalThis.__fallbackInstallationError || null,
                          appServerPatchInstalled: window[{MODEL_PICKER_PATCH_KEY:?}]?.appServerPatchInstalled || false,
                          clientCount: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerDiscovery?.clientCount || 0,
                          initializedRegistry: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerRegistryClasses?.includes(AppServerRegistry) || false,
                        }})"#
                    ))
                    .expect("read app-server-manager-hooks result"),
            )
            .expect("parse app-initial fallback result");
            assert_eq!(result["status"], "ok");
            assert_eq!(result["error"], Value::Null);
            assert_eq!(result["appServerPatchInstalled"], true);
            assert_eq!(result["clientCount"], 1);
            assert_eq!(result["initializedRegistry"], true);
        });
    }

    #[test]
    fn renderer_discovery_falls_back_to_app_initial_registry_chunk() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "app-initial-fallback-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"
{setup}
const scope = {{
  chain: {{}}, node: {{}}, queryClient: {{
    getQueryCache() {{ return {{ getAll: () => [] }}; }},
    getQueryData() {{}}, setQueryData() {{}},
  }},
  get(key) {{ return key === "local" ? manager : []; }},
  set() {{}}, watch() {{}},
}};
root.__reactContainerTest.memoizedProps.scope = scope;
class AppServerRegistry {{
  scope;
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
// Model initialized imports owned by this exact current runtime. A mismatched
// fingerprint must still invalidate them (covered by reinjection tests).
document.baseURI = "https://codex.test/index.html";
document.scripts = [
  {{src: "https://codex.test/assets/app-shared-fixture.js", type: "module"}},
  {{src: "https://codex.test/assets/app-initial-fixture.js", type: "module"}},
];
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: "app-initial-fallback-test",
  modulePromises: new Map([
    ["app-shared-", Promise.resolve({{}})],
    ["app-initial-", Promise.resolve({{AppServerRegistry}})],
  ]),
}};
const installation = {script};
installation.then(value => {{ globalThis.__fallbackInstallation = value; }}, error => {{ globalThis.__fallbackInstallationError = String(error); }});
"#
            ))
            .expect("start app-initial fallback probe");
        });
        while runtime
            .execute_pending_job()
            .expect("run app-initial fallback jobs")
        {}
        context.with(|ctx| {
            let result: Value = serde_json::from_str(
                &ctx
                    .eval::<String, _>(format!(
                        r#"JSON.stringify({{
                          status: globalThis.__fallbackInstallation?.status || null,
                          error: globalThis.__fallbackInstallationError || null,
                          appServerPatchInstalled: window[{MODEL_PICKER_PATCH_KEY:?}]?.appServerPatchInstalled || false,
                          clientCount: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerDiscovery?.clientCount || 0,
                          initializedRegistry: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerRegistryClasses?.includes(AppServerRegistry) || false,
                        }})"#
                    ))
                    .expect("read app-initial fallback result"),
            )
            .expect("parse app-initial fallback result");
            assert_eq!(result["status"], "ok");
            assert_eq!(result["error"], Value::Null);
            assert_eq!(result["appServerPatchInstalled"], true);
            assert_eq!(result["clientCount"], 1);
            assert_eq!(result["initializedRegistry"], true);
        });
    }

    #[test]
    fn codex_app_renderer_resources_are_valid_javascript_fragments() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let fragments = [
            catalog_payload_selection_core_script(),
            app_server_model_list_scope_core_script(),
            model_picker_patch_core_script(),
            include_str!("resources/codex_desktop/native_boolean_reasoning.js"),
            include_str!("resources/codex_desktop/model_picker_cache_lifecycle.js"),
            include_str!("resources/codex_desktop/model_picker_release.js"),
            guardian_v2_compatibility_patch_core_script(),
            app_server_request_normalization_core_script(),
            history_lineage_hydration_core_script(),
            app_server_module_client_discovery_core_script(),
            include_str!("resources/codex_desktop/request_health_warning.js"),
            include_str!("resources/codex_desktop/summary_handoff.js"),
            codex_continuation_core_script(),
            include_str!("resources/codex_desktop/owner_remote_view.js"),
            include_str!("resources/codex_desktop/native_usage_limit_observer.js"),
            include_str!("resources/codex_desktop/renderer_runtime.js"),
        ];

        context.with(|ctx| {
            for (index, fragment) in fragments.iter().enumerate() {
                let encoded = serde_json::to_string(fragment).expect("encode renderer fragment");
                let parsed: bool = ctx
                    .eval(format!("new Function({encoded}); true"))
                    .unwrap_or_else(|error| panic!("parse renderer fragment {index}: {error}"));
                assert!(parsed);
            }
        });
    }

    #[test]
    fn codex_app_runtime_template_resolves_every_slot() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(!script.contains("__CCSWITCH_"));
        assert!(script.contains("const incomingPayload = {"));
        assert!(script.contains("else cancelCodexModelPickerReleaseRefresh();"));
        assert!(script.contains("pickerDiagnostics: codexModelPickerDiagnostics()"));
        assert!(script.contains("state.requestHealthWarningsSuppressed = "));
        assert!(script.contains("state.readCodexOwnerRemoteView = "));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
    }

    #[test]
    fn codex_renderer_identity_is_a_content_fingerprint_of_the_assembled_runtime() {
        let fingerprint = codex_renderer_runtime_fingerprint();
        assert!(fingerprint.starts_with("sha256-"));
        assert_eq!(fingerprint.len(), "sha256-".len() + 64);

        let template = codex_renderer_runtime_template_for_fingerprint();
        assert!(!template.contains("__CCSWITCH_"));
        assert!(template.contains("const rendererRuntimeFingerprint ="));
        assert!(template.contains("__ccswitch_runtime_fingerprint_slot__"));
        assert!(
            template.contains(include_str!("resources/codex_desktop/webpack_discovery.js").trim())
        );
        assert!(template.contains(
            include_str!("resources/codex_desktop/native_reasoning_visibility.js").trim()
        ));
        assert!(template
            .contains(include_str!("resources/codex_desktop/native_boolean_reasoning.js").trim()));

        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());
        assert!(!script.contains("rendererSchedulerVersion"));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            fingerprint
        )));
    }

    #[test]
    fn codex_app_runtime_template_preserves_literal_provider_metadata() {
        let literal_metadata = [
            "{{braces}} ${template} \"quotes\" \\backslash",
            "__CCSWITCH_CATALOG_PAYLOAD__",
            "__CCSWITCH_CATALOG_RELEASED__",
            "__CCSWITCH_PATCH_KEY__",
            "__CCSWITCH_RENDERER_RUNTIME_FINGERPRINT__",
            "/*__CCSWITCH_CATALOG_PAYLOAD_SELECTION_CORE__*/",
            "/*__CCSWITCH_MODEL_PICKER_RELEASE_CORE__*/",
            "/*__CCSWITCH_QUERY_CACHE_LIFECYCLE_CORE__*/",
            "/*__CCSWITCH_MODEL_PATCH_CORE__*/",
            "/*__CCSWITCH_NATIVE_BOOLEAN_REASONING_CORE__*/",
            "/*__CCSWITCH_GUARDIAN_V2_PATCH_CORE__*/",
            "/*__CCSWITCH_REQUEST_NORMALIZATION_CORE__*/",
            "/*__CCSWITCH_HISTORY_LINEAGE_HYDRATION_CORE__*/",
            "/*__CCSWITCH_MODULE_CLIENT_DISCOVERY_CORE__*/",
            "/*__CCSWITCH_WEBPACK_DISCOVERY_CORE__*/",
            "/*__CCSWITCH_NATIVE_REASONING_VISIBILITY_CORE__*/",
            "/*__CCSWITCH_MODEL_PICKER_DIAGNOSTICS_CORE__*/",
            "/*__CCSWITCH_REQUEST_HEALTH_WARNING_CORE__*/",
            "/*__CCSWITCH_SUMMARY_HANDOFF_CORE__*/",
            "/*__CCSWITCH_CODEX_CONTINUATION_CORE__*/",
            "/*__CCSWITCH_OWNER_REMOTE_VIEW_CORE__*/",
            "/*__CCSWITCH_APP_SERVER_MODEL_LIST_SCOPE_CORE__*/",
            "__CCSWITCH_REQUEST_HEALTH_SUPPRESSED__",
            "__CCSWITCH_MANUAL_SUMMARY_PROMPT__",
        ]
        .join("\n");
        let catalog = CodexModelCatalogProjection {
            default_model: Some("literal-model".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["literal-model".to_string()],
            models: vec![json!({"model": "literal-model", "description": literal_metadata})],
        };
        let script = build_model_picker_unlock_script(&catalog);
        let payload_literal = script
            .lines()
            .find_map(|line| line.trim().strip_prefix("const incomingPayload = "))
            .and_then(|line| line.strip_suffix(';'))
            .expect("find serialized renderer payload");
        let actual: Value = serde_json::from_str(payload_literal).expect("parse literal payload");
        assert_eq!(
            actual,
            serde_json::to_value(&catalog).expect("encode catalog")
        );

        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let encoded = serde_json::to_string(&script).expect("encode renderer script");
        context.with(|ctx| {
            let parsed: bool = ctx
                .eval(format!("new Function({encoded}); true"))
                .expect("parse renderer script containing literal metadata");
            assert!(parsed);
        });
    }

    #[test]
    fn codex_app_compatibility_script_is_valid_javascript() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());
        let encoded = serde_json::to_string(&script).expect("encode renderer script");

        context.with(|ctx| {
            let parsed: bool = ctx
                .eval(format!("new Function({encoded}); true"))
                .expect("parse renderer compatibility script");
            assert!(parsed);
        });
    }

    #[test]
    fn renderer_compatibility_observation_accepts_cache_only_picker_proof() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({
                "model": "relay",
                "supported_reasoning_levels": ["high", "max", "ultra"]
            })],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let picker_core = model_picker_patch_core_script();
        let discovery_core = app_server_module_client_discovery_core_script();
        let diagnostics_core = include_str!("resources/codex_desktop/model_picker_diagnostics.js");
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
{picker_core}
{discovery_core}
{diagnostics_core}
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const selected = {{models: [{{model: "relay", supportedReasoningEfforts: ["high", "max", "ultra"].map(reasoningEffort => ({{reasoningEffort}}))}}], hasModelSupportingMaxReasoningEffort: true, hasModelSupportingUltraReasoningEffort: true}};
const observer = {{options: {{queryKey: key}}, getCurrentResult() {{ return {{status: "success", data: selected}}; }} }};
const cache = {{getAll() {{ return [{{queryKey: key, observers: [observer]}}]; }} }};
state.reasoningQueryCaches = new Map([[cache, {{}}]]);
state.readCodexModelPickerDiagnostics = codexModelPickerDiagnostics;
const diagnostic = state.readCodexModelPickerDiagnostics();
const ready = {probe};
selected.models[0].supportedReasoningEfforts = selected.models[0].supportedReasoningEfforts.filter(level => level.reasoningEffort !== "max");
const mismatch = {probe};
const requestHookInvented = state.appServerPatchInstalled === true;
JSON.stringify({{diagnostic, ready, mismatch, requestHookInvented}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute cache-only observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse cache-only observation");
            assert_eq!(result["diagnostic"]["status"], "ready");
            assert_eq!(result["diagnostic"]["successObserverCount"], 1);
            assert_eq!(result["diagnostic"]["selectedMaxModelCount"], 1);
            assert_eq!(result["diagnostic"]["selectedUltraModelCount"], 1);
            assert_eq!(
                result["ready"],
                json!({
                    "current": true,
                    "pickerStatus": "ready",
                    "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        selected_max_model_count: 1,
                        selected_ultra_model_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(result["mismatch"]["pickerStatus"], "mismatch");
            assert_eq!(result["mismatch"]["appServerReady"], false);
            assert_eq!(result["requestHookInvented"], false);
        });
    }

    #[tokio::test]
    async fn renderer_compatibility_observation_preserves_cache_only_proof_at_rpc_boundary() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind simulated compatibility listener");
        let address = listener.local_addr().expect("read compatibility address");
        let responses = vec![
            json!({"current": true, "pickerStatus": "ready", "appServerReady": false}),
            json!({"current": false, "pickerStatus": "ready", "appServerReady": false}),
            json!({"current": true, "pickerStatus": "future_status", "appServerReady": false}),
            json!({"current": true, "pickerStatus": "ready"}),
        ];
        let server = tokio::spawn(async move {
            for value in responses {
                let (socket, _) = listener
                    .accept()
                    .await
                    .expect("accept compatibility connection");
                let mut socket = tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("accept compatibility websocket");
                loop {
                    let message = socket
                        .next()
                        .await
                        .expect("read compatibility command")
                        .expect("valid compatibility command");
                    let command: Value = serde_json::from_str(message.to_text().unwrap())
                        .expect("parse compatibility command");
                    let evaluating = command["method"] == "Runtime.evaluate";
                    let result = if evaluating {
                        json!({"result": {"value": value}})
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .expect("reply to compatibility command");
                    if evaluating {
                        break;
                    }
                }
            }
        });
        let url = format!("ws://{address}");
        let catalog = CodexModelCatalogProjection::empty();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let ready = inspect_codex_renderer_compatibility(&url, &probe)
            .await
            .expect("read cache-only picker proof");
        let stale = inspect_codex_renderer_compatibility(&url, &probe)
            .await
            .expect("read stale picker proof");
        let unknown = inspect_codex_renderer_compatibility(&url, &probe).await;
        let incomplete = inspect_codex_renderer_compatibility(&url, &probe).await;
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("compatibility fixture must complete")
            .expect("finish compatibility fixture");
        assert!(ready.current);
        assert_eq!(ready.picker_status, CodexModelPickerReadiness::Ready);
        assert!(!ready.app_server_ready);
        assert_eq!(stale, CodexRendererCompatibilityObservation::default());
        assert!(unknown.is_err(), "unknown readiness must stay fail-closed");
        assert!(
            incomplete.is_err(),
            "missing telemetry must stay fail-closed"
        );
    }

    #[test]
    fn renderer_compatibility_observation_separates_bootstrap_from_picker_readiness() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay"})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
const diagnosticsUnavailable = probe();
const diagnostics = (status) => ({{status, pickerObserverCount: 1, successObserverCount: 1, nativeVisibilityUnverifiedObserverCount: 0}});
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("pending"), successObserverCount: 0, pendingObserverCount: 1}});
const pending = probe();
state.readCodexModelPickerDiagnostics = () => diagnostics("ready");
const cacheOnlyReady = probe();
state.appServerPatchInstalled = true;
const ready = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("unverified"), pickerObserverCount: 3, successObserverCount: 3, nativeVisibilityUnverifiedObserverCount: 3, privateDetail: "unserialized_diagnostic_detail"}});
const nativeUnverified = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("unverified"), pickerObserverCount: 3, successObserverCount: 3, booleanControlUnverifiedModelCount: 2, booleanControlReadyModelCount: 1, privateDetail: "unserialized_boolean_detail"}});
const booleanUnverified = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: 1, booleanControlReadyModelCount: 0}});
const inconsistentBooleanReady = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: -1, booleanControlReadyModelCount: 1}});
const malformedBooleanCounts = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: 0, booleanControlReadyModelCount: 2}});
const booleanReady = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "ready"}});
const legacyDiagnostics = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "mismatch"}});
const mismatch = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "error"}});
const error = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "unrecognized"}});
const unknown = probe();
state.readCodexModelPickerDiagnostics = () => ({{}});
const missingStatus = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "not_required"}});
const noncanonical = probe();
state.readCodexModelPickerDiagnostics = () => {{ throw new Error("redacted diagnostic failure"); }};
const unreadable = probe();
state.interval = null;
const stopped = probe();
JSON.stringify({{diagnosticsUnavailable, pending, cacheOnlyReady, ready, nativeUnverified, booleanUnverified, inconsistentBooleanReady, malformedBooleanCounts, booleanReady, legacyDiagnostics, mismatch, error, unknown, missingStatus, noncanonical, unreadable, stopped}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute renderer observation");
            let result: Value = serde_json::from_str(&result).expect("parse renderer observation");
            assert_eq!(
                result["pending"],
                json!({
                    "current": true, "pickerStatus": "pending", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        pending_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["observer_pending"]
                })
            );
            assert_eq!(
                result["cacheOnlyReady"],
                json!({
                    "current": true, "pickerStatus": "ready", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(
                result["ready"],
                json!({
                    "current": true, "pickerStatus": "ready", "appServerReady": true,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(result["nativeUnverified"]["pickerStatus"], "unverified");
            assert_eq!(
                result["nativeUnverified"]["pickerDiagnostics"]["successObserverCount"],
                3
            );
            assert_eq!(
                result["nativeUnverified"]["pickerDiagnostics"]
                    ["nativeVisibilityUnverifiedObserverCount"],
                3
            );
            assert_eq!(
                result["nativeUnverified"]["pickerVerificationIssues"],
                json!(["native_visibility_unverified"])
            );
            assert!(result["nativeUnverified"]["pickerDiagnostics"]
                .get("status")
                .is_none());
            assert!(!result
                .to_string()
                .contains("unserialized_diagnostic_detail"));
            assert_eq!(result["booleanUnverified"]["pickerStatus"], "unverified");
            assert_eq!(
                result["booleanUnverified"]["pickerDiagnostics"]
                    ["booleanControlUnverifiedModelCount"],
                2
            );
            assert_eq!(
                result["booleanUnverified"]["pickerDiagnostics"]["booleanControlReadyModelCount"],
                1
            );
            assert_eq!(
                result["booleanUnverified"]["pickerVerificationIssues"],
                json!(["boolean_control_unverified"])
            );
            assert!(!result.to_string().contains("unserialized_boolean_detail"));
            assert_eq!(
                result["inconsistentBooleanReady"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["inconsistentBooleanReady"]["pickerVerificationIssues"],
                json!(["boolean_control_unverified"])
            );
            assert_eq!(
                result["malformedBooleanCounts"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["malformedBooleanCounts"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable"])
            );
            assert_eq!(result["booleanReady"]["pickerStatus"], "ready");
            assert_eq!(
                result["booleanReady"]["pickerDiagnostics"]["booleanControlReadyModelCount"],
                2
            );
            assert_eq!(
                result["booleanReady"]["pickerVerificationIssues"],
                json!([])
            );
            assert_eq!(result["legacyDiagnostics"]["pickerStatus"], "unverified");
            assert!(result["legacyDiagnostics"]["pickerVerificationIssues"]
                .as_array()
                .unwrap()
                .contains(&json!("diagnostics_unavailable")));
            assert_eq!(
                result["diagnosticsUnavailable"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["diagnosticsUnavailable"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable"])
            );
            assert_eq!(result["mismatch"]["pickerStatus"], "mismatch");
            assert_eq!(result["error"]["pickerStatus"], "error");
            for label in ["unknown", "missingStatus", "noncanonical", "unreadable"] {
                assert_eq!(result[label]["current"], true);
                assert_eq!(result[label]["pickerStatus"], "unverified");
            }
            assert_eq!(
                result["stopped"],
                json!({
                    "current": false, "pickerStatus": "unverified", "appServerReady": false,
                    "pickerDiagnostics": null,
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["runtime_not_current"]
                })
            );
        });
    }

    #[test]
    fn renderer_compatibility_probe_reports_composer_options_independently_of_query_readiness() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay", "supported_reasoning_levels": ["high", "max"]})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
state.readCodexModelPickerDiagnostics = () => ({{status: "ready", pickerObserverCount: 1, successObserverCount: 1, selectedMaxModelCount: 1, nativeVisibilityUnverifiedObserverCount: 0}});
const withoutReader = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: ["high"], catalogDeclaresMax: true, privateDetail: "unsent"}});
const composerMissingMax = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: [null], catalogDeclaresMax: true}});
const malformed = probe();
state.readCodexComposerEffortOptions = () => {{ throw new Error("unreadable composer"); }};
const unreadable = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: ["high", "max"], catalogDeclaresMax: true}});
state.rendererRuntimeFingerprint = "stale";
const stale = probe();
JSON.stringify({{withoutReader, composerMissingMax, malformed, unreadable, stale}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute composer options probe");
            let result: Value =
                serde_json::from_str(&result).expect("parse composer options probe");
            let observation: CodexRendererCompatibilityObservation =
                serde_json::from_value(result["composerMissingMax"].clone())
                    .expect("decode live composer evidence");
            assert_eq!(observation.picker_status, CodexModelPickerReadiness::Ready);
            assert_eq!(
                result["composerMissingMax"]["composerEffortOptions"],
                json!({"model": "relay", "efforts": ["high"], "catalogDeclaresMax": true})
            );
            assert_eq!(
                observation.composer_effort_options,
                Some(CodexComposerEffortOptions {
                    model: "relay".into(),
                    efforts: vec!["high".into()],
                    catalog_declares_max: true,
                })
            );
            for label in ["withoutReader", "malformed", "unreadable"] {
                assert_eq!(result[label]["pickerStatus"], "ready");
                assert_eq!(result[label]["composerEffortOptions"], Value::Null);
            }
            assert_eq!(result["stale"]["current"], false);
            assert_eq!(result["stale"]["composerEffortOptions"], Value::Null);
        });
    }

    #[test]
    fn renderer_compatibility_probe_rejects_malformed_diagnostic_counts() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay"})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
const baseDiagnostics = {{status: "ready", pickerObserverCount: 1, successObserverCount: 1, nativeVisibilityUnverifiedObserverCount: 0}};
const malformedCountKeys = [
  "pickerObserverCount",
  "successObserverCount",
  "errorObserverCount",
  "pendingObserverCount",
  "unsupportedObserverCount",
  "unreadableObserverCount",
  "nativeVisibilityUnverifiedObserverCount",
  "booleanControlUnverifiedModelCount",
  "booleanControlReadyModelCount",
  "booleanControlNotObservedModelCount",
  "effortMismatchCount",
  "flagMismatchCount",
  "missingMaxModelCount",
  "missingUltraModelCount",
  "selectedMaxModelCount",
  "selectedUltraModelCount",
];
const malformed = {{}};
for (const key of malformedCountKeys) {{
  state.readCodexModelPickerDiagnostics = () => ({{...baseDiagnostics, [key]: -1}});
  malformed[key] = probe();
}}
state.readCodexModelPickerDiagnostics = () => ({{...baseDiagnostics, status: "error", errorObserverCount: -1}});
const malformedError = probe();
JSON.stringify({{malformed, malformedError}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx
                .eval(script)
                .expect("execute malformed diagnostics observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse malformed diagnostics observation");
            for key in [
                "pickerObserverCount",
                "successObserverCount",
                "errorObserverCount",
                "pendingObserverCount",
                "unsupportedObserverCount",
                "unreadableObserverCount",
                "nativeVisibilityUnverifiedObserverCount",
                "booleanControlUnverifiedModelCount",
                "booleanControlReadyModelCount",
                "booleanControlNotObservedModelCount",
                "effortMismatchCount",
                "flagMismatchCount",
                "missingMaxModelCount",
                "missingUltraModelCount",
                "selectedMaxModelCount",
                "selectedUltraModelCount",
            ] {
                assert_eq!(result["malformed"][key]["pickerStatus"], "unverified");
                assert!(result["malformed"][key]["pickerVerificationIssues"]
                    .as_array()
                    .is_some_and(|issues| issues.contains(&json!("diagnostics_unavailable"))));
            }
            assert_eq!(result["malformedError"]["pickerStatus"], "error");
            assert_eq!(
                result["malformedError"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable", "observer_error"])
            );
        });
    }

    #[test]
    fn renderer_compatibility_observation_distinguishes_empty_from_unavailable_catalog() {
        let empty = CodexModelCatalogProjection {
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_available: true,
            ..CodexModelCatalogProjection::empty()
        };
        let unavailable = CodexModelCatalogProjection {
            catalog_available: false,
            ..empty.clone()
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let empty_payload = serde_json::to_string(&empty).expect("serialize empty catalog");
        let unavailable_payload =
            serde_json::to_string(&unavailable).expect("serialize unavailable catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let empty_probe = codex_renderer_compatibility_probe_script(&empty);
        let unavailable_probe = codex_renderer_compatibility_probe_script(&unavailable);
        let script = format!(
            r#"
const window = {{}};
const state = {{payload: {empty_payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true,
  readCodexModelPickerDiagnostics: () => ({{status: "not_required"}})}};
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const empty = {empty_probe};
state.payload = {unavailable_payload};
const unavailable = {unavailable_probe};
state.payload = {{...{empty_payload}, modelNames: ["stale"], models: [{{model: "stale"}}]}};
const staleAfterEmpty = {empty_probe};
JSON.stringify({{empty, unavailable, staleAfterEmpty}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx
                .eval(script)
                .expect("execute empty/unavailable observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse empty/unavailable observation");
            assert_eq!(
                result["empty"],
                json!({
                    "current": true, "pickerStatus": "not_required", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts::default(),
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(
                result["unavailable"],
                json!({
                    "current": true, "pickerStatus": "unverified", "appServerReady": false,
                    "pickerDiagnostics": null,
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["catalog_unavailable"]
                })
            );
            assert_eq!(result["staleAfterEmpty"]["current"], false);
        });
    }

    #[test]
    fn renderer_compatibility_probe_rejects_reloads_stale_versions_and_changed_metadata() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay", "inputModalities": ["text", "image"]})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const window = {{}};
const probe = () => ({probe}).current;
const reloaded = probe();
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const current = probe();
state.payload.models[0].inputModalities = ["text"];
const changedMetadata = probe();
state.payload = {payload};
state.rendererRuntimeFingerprint = "old";
const staleVersion = probe();
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
state.interval = null;
const stopped = probe();
JSON.stringify({{reloaded, current, changedMetadata, staleVersion, stopped}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute renderer probe");
            assert_eq!(
                serde_json::from_str::<Value>(&result).unwrap(),
                json!({
                    "reloaded": false, "current": true, "changedMetadata": false,
                    "staleVersion": false, "stopped": false
                })
            );
        });
    }

    #[tokio::test]
    async fn compatibility_install_evaluates_each_document_without_session_scoped_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind CDP test listener");
        let address = listener.local_addr().expect("read CDP test address");
        let server = tokio::spawn(async move {
            let mut methods = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.expect("accept CDP connection");
                let mut socket = tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("accept CDP websocket");
                for _ in 0..2 {
                    let message = socket
                        .next()
                        .await
                        .expect("read command")
                        .expect("valid command");
                    let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    let method = command["method"].as_str().unwrap();
                    methods.push(method.to_string());
                    let result = if method == "Runtime.evaluate" {
                        json!({"result": {"value": {
                            "status": "ok", "patchKey": MODEL_PICKER_PATCH_KEY,
                            "modelCount": 0, "appServerPatchInstalled": true
                        }}})
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .expect("reply to command");
                }
            }
            methods
        });
        for _ in 0..2 {
            let evidence = install_script(&format!("ws://{address}"), "true", None)
                .await
                .expect("install current document script");
            assert!(evidence.app_server_patch_installed);
        }
        assert_eq!(
            server.await.unwrap(),
            vec![
                "Runtime.enable",
                "Runtime.evaluate",
                "Runtime.enable",
                "Runtime.evaluate"
            ]
        );
    }

    /// 验证 CDP 返回值能准确区分“脚本已安装”和“原生历史同步已请求”。
    #[test]
    fn compatibility_evidence_reads_native_history_sync_result() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "historySync": {
                            "requested": true,
                            "complete": false,
                            "afterCount": 17
                        },
                        "historyQueryPatch": {
                            "patched": true,
                            "refreshRequested": true
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("compatibility evidence");
        assert!(evidence.history_sync_requested);
        assert_eq!(evidence.history_catalog_complete, Some(false));
        assert_eq!(evidence.history_catalog_count, Some(17));
        assert!(evidence.all_provider_history_patched);
        assert!(evidence.history_refresh_requested);
    }

    #[test]
    fn compatibility_evidence_distinguishes_catalog_delivery_from_hook_readiness() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "modelCount": 36,
                        "catalogDiagnostics": {
                            "reasoningModelCount": 25,
                            "maxEffortModelCount": 16,
                            "ultraEffortModelCount": 9
                        },
                        "reasoningQueryCacheCount": 0,
                        "catalogPayloadPreserved": true,
                        "appServerPatchInstalled": false,
                        "pickerDiagnostics": {
                            "status": "mismatch",
                            "pickerObserverCount": 1,
                            "effortMismatchCount": 1,
                            "missingMaxModelCount": 1
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("catalog delivery evidence");
        assert_eq!(evidence.model_count, 36);
        assert_eq!(
            evidence.catalog_diagnostics,
            Some(CodexModelCatalogDiagnostics {
                reasoning_model_count: 25,
                max_effort_model_count: 16,
                ultra_effort_model_count: 9,
            })
        );
        assert_eq!(evidence.reasoning_query_cache_count, Some(0));
        assert!(evidence.catalog_payload_preserved);
        assert!(!evidence.app_server_patch_installed);
        assert_eq!(
            evidence.picker_diagnostics,
            Some(CodexModelPickerDiagnostics {
                status: CodexModelPickerReadiness::Mismatch,
                picker_observer_count: 1,
                effort_mismatch_count: 1,
                missing_max_model_count: 1,
                ..Default::default()
            })
        );
    }

    #[test]
    fn compatibility_evidence_does_not_invent_missing_or_invalid_catalog_diagnostics() {
        for diagnostics in [
            None,
            Some(Value::Null),
            Some(json!({"reasoningModelCount": 1})),
            Some(json!({
                "reasoningModelCount": -1,
                "maxEffortModelCount": 0,
                "ultraEffortModelCount": 0
            })),
        ] {
            let mut value = json!({
                "status": "ok",
                "patchKey": MODEL_PICKER_PATCH_KEY,
                "historySync": {"requested": true}
            });
            if let Some(diagnostics) = diagnostics {
                value["catalogDiagnostics"] = diagnostics;
            }
            let evaluation = json!({"result": {"result": {"value": value}}});

            let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
                .expect("history compatibility remains usable without catalog diagnostics");
            assert_eq!(evidence.catalog_diagnostics, None);
            assert_eq!(evidence.reasoning_query_cache_count, None);
            assert!(!evidence.catalog_payload_preserved);
            assert!(!evidence.app_server_patch_installed);
            assert!(evidence.history_sync_requested);
        }
    }

    #[test]
    fn compatibility_evidence_does_not_report_history_ready_after_hydration_failure() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "historySync": {"requested": true, "complete": true},
                        "historyQueryPatch": {
                            "patched": true,
                            "refreshRequested": true,
                            "lineageHydration": {
                                "repaired": [],
                                "deferred": [],
                                "failed": [{"id": "thread-1", "error": "resume failed"}]
                            }
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("compatibility evidence");
        assert!(evidence.all_provider_history_patched);
        assert!(!evidence.history_refresh_requested);
    }

    /// 验证 Desktop 可执行文件缺失时，错误信息不会被误读成不支持 CLI/app-server。
    #[test]
    fn desktop_executable_missing_message_preserves_cli_support_boundary() {
        let message = codex_desktop_executable_not_found_message();
        assert!(message.contains("Desktop menu unlock flow"));
        assert!(message.contains("will not launch CLI/app-server codex as an Electron shell"));
        assert!(message.contains("Codex CLI/app-server is still supported"));
        assert!(message.contains("model_catalog_json"));
        assert!(message.contains("/v1/models"));
    }

    #[test]
    fn shared_cdp_port_requires_explicit_codex_target() {
        let targets = vec![CdpTarget {
            id: "chrome-page".to_string(),
            target_type: "page".to_string(),
            title: "Chrome".to_string(),
            url: "https://example.com".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, 9222).is_err());
    }

    #[test]
    fn cdp_port_rejects_spoofed_codex_url_without_codex_title() {
        let targets = vec![CdpTarget {
            id: "spoofed-codex".to_string(),
            target_type: "page".to_string(),
            title: "Other Electron App".to_string(),
            url: "app://codex/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
    }

    #[test]
    fn cdp_port_rejects_non_local_or_mismatched_websocket_target() {
        for websocket_url in [
            "ws://192.0.2.10:9229/devtools/page/1",
            "ws://127.0.0.1:9228/devtools/page/1",
            "wss://127.0.0.1:9229/devtools/page/1",
            "ws://localhost:9229/devtools/page/1",
            "ws://user:pass@127.0.0.1:9229/devtools/page/1",
            "ws://127.0.0.1:9229/devtools/page/1?token=unexpected",
            "ws://127.0.0.1:9229/devtools/page/1#fragment",
        ] {
            let targets = vec![CdpTarget {
                id: "codex-page".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/index.html".to_string(),
                web_socket_debugger_url: Some(websocket_url.to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            }];

            assert!(
                pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err(),
                "unexpectedly accepted websocket URL {websocket_url}"
            );
        }
    }

    #[test]
    fn cdp_endpoint_identity_accepts_numeric_ipv6_loopback_websockets() {
        assert!(cdp_websocket_url_is_local(
            "ws://[::1]:9229/devtools/page/1",
            DEFAULT_CODEX_DEBUG_PORT,
        ));
    }

    #[test]
    fn cdp_endpoint_identity_does_not_trust_an_unverified_codex_title() {
        let targets = vec![CdpTarget {
            id: "unverified-shell".to_string(),
            target_type: "page".to_string(),
            title: "Codex".to_string(),
            url: "app://codex/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            false,
        )
        .is_err());
    }
    fn cdp_endpoint_test_target(endpoint: IpAddr) -> CdpTarget {
        cdp_endpoint_test_target_on_port(DEFAULT_CODEX_DEBUG_PORT, endpoint)
    }

    fn cdp_endpoint_test_target_on_port(port: u16, endpoint: IpAddr) -> CdpTarget {
        CdpTarget {
            id: endpoint.to_string(),
            target_type: "page".to_string(),
            title: "Codex".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some(format!(
                "ws://{}/devtools/page/1",
                std::net::SocketAddr::new(endpoint, port)
            )),
            source_endpoint: Some(endpoint),
        }
    }

    fn cdp_endpoint_test_processes() -> Vec<crate::commands::CodexAppServerProcessDiagnostics> {
        vec![crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: Some(r"C:\WindowsApps\OpenAI.Codex_fixture\ChatGPT.exe".to_string()),
            command_line: Some("ChatGPT.exe".to_string()),
            started_at: Some("2026-08-01T12:00:00+08:00".to_string()),
            is_app_server: false,
        }]
    }

    #[test]
    fn unix_cdp_listener_distinguishes_no_matches_from_native_query_errors() {
        assert_eq!(parse_unix_cdp_listener_pids(Some(1), b"", b""), Ok(vec![]));
        assert_eq!(
            parse_unix_cdp_listener_pids(Some(0), b"p42\np41\np42\n", b""),
            Ok(vec![41, 42])
        );
        assert!(parse_unix_cdp_listener_pids(Some(1), b"", b"permission denied").is_err());
        assert!(parse_unix_cdp_listener_pids(Some(0), b"p41\ninvalid\n", b"").is_err());
        assert!(parse_unix_cdp_listener_pids(None, b"", b"").is_err());
    }

    #[tokio::test]
    async fn linux_cdp_fallback_confirms_only_ports_absent_from_both_tcp_tables() {
        let port = 9222;
        let header4 = "  sl  local_address rem_address   st tx_queue rx_queue\n";
        let header6 = "  sl  local_address  remote_address  st tx_queue rx_queue\n";
        let listener4 = "  0: 00000000:2406 00000000:0000 0A 00000000:00000000\n";
        let listener6 = "  0: 00000000000000000000000000000000:2406 00000000000000000000000000000000:0000 0A 00000000:00000000\n";
        let established4 = listener4.replace("0A", "01");
        let other_port6 = listener6.replace("2406", "2407");

        for (tcp4, tcp6, complete) in [
            (header4.to_string(), header6.to_string(), true),
            (
                format!("{header4}{established4}"),
                format!("{header6}{other_port6}"),
                true,
            ),
            (format!("{header4}{listener4}"), header6.to_string(), false),
            (header4.to_string(), format!("{header6}{listener6}"), false),
            (header4.to_string(), String::new(), false),
            (format!("{header4}invalid\n"), header6.to_string(), false),
            (
                format!("{header4}{}", established4.trim_end()),
                header6.to_string(),
                false,
            ),
        ] {
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |port| {
                    futures::future::ready(confirm_linux_cdp_listener_absence(
                        port,
                        tcp4.as_bytes(),
                        tcp6.as_bytes(),
                        Instant::now() + Duration::from_secs(1),
                    ))
                },
                |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                    panic!("kernel tables cannot verify listener ownership")
                },
            )
            .await;
            assert_eq!(discovery.complete, complete);
            assert!(discovery.pages_by_port.is_empty());
            assert_eq!(discovery.pending_port, None);
        }
        assert!(confirm_linux_cdp_listener_absence(
            port,
            header4.as_bytes(),
            header6.as_bytes(),
            Instant::now()
        )
        .is_err());
    }

    #[tokio::test]
    async fn unix_cdp_discovery_distinguishes_absent_unconfirmed_and_pending_listeners() {
        let port = DEFAULT_CODEX_DEBUG_PORT;
        for (listener, expected_complete) in [(Ok(None), true), (Err(()), false)] {
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |_| futures::future::ready(listener.clone()),
                |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                    panic!("HTTP requires verified listener ownership")
                },
            )
            .await;
            assert_eq!(discovery.complete, expected_complete);
            assert_eq!(discovery.pending_port, None);
            assert!(discovery.pages_by_port.is_empty());
        }

        for renderer_ready in [false, true] {
            let mut queries = 0;
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |_| {
                    queries += 1;
                    futures::future::ready(Ok(Some(vec![41])))
                },
                |port, endpoint| {
                    futures::future::ready(if renderer_ready {
                        Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)])
                    } else {
                        Err("renderer unavailable".to_string())
                    })
                },
            )
            .await;
            assert_eq!(discovery.complete, renderer_ready);
            assert_eq!(discovery.pending_port, (!renderer_ready).then_some(port));
            assert_eq!(discovery.page_port(), renderer_ready.then_some(port));
            assert_eq!(queries, if renderer_ready { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn unix_cdp_discovery_discards_targets_when_the_listener_changes() {
        let port = DEFAULT_CODEX_DEBUG_PORT;
        let mut snapshots = [41, 42].into_iter();
        let discovery = discover_cdp_targets_on_unix_ports(
            &[port],
            |_| futures::future::ready(Ok(Some(vec![snapshots.next().unwrap()]))),
            |port, endpoint| {
                futures::future::ready(Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)]))
            },
        )
        .await;
        assert!(!discovery.complete);
        assert_eq!(discovery.pending_port, None);
        assert!(discovery.pages_by_port.is_empty());
    }

    #[tokio::test]
    async fn cdp_discovery_reconnects_to_an_owned_nonstandard_port_after_renderer_loads() {
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let port = 41823;
        let processes = cdp_endpoint_test_processes();
        let rows = "41823|::1|41\n9229|127.0.0.1|90\n58436|fe80::1%11|41";
        for renderer_loaded in [false, true] {
            let mut snapshots = Vec::new();
            let discovery = discover_cdp_targets_with_snapshots(
                None,
                |requested_ports| {
                    let snapshot = WindowsCdpListenerSnapshot::parse(
                        requested_ports.as_deref(),
                        Some(if requested_ports.is_none() {
                            rows
                        } else {
                            "41823|::1|41"
                        }),
                        Some(&processes),
                    );
                    snapshots.push(requested_ports);
                    futures::future::ready(snapshot)
                },
                |candidate, endpoint| {
                    assert_eq!((candidate, endpoint), (port, ipv6));
                    let pages = renderer_loaded
                        .then(|| cdp_endpoint_test_target_on_port(port, endpoint))
                        .into_iter()
                        .collect();
                    futures::future::ready(Ok(pages))
                },
            )
            .await;
            assert_eq!(discovery.attempted_ports, [port]);
            assert_eq!(discovery.page_port(), renderer_loaded.then_some(port));
            assert_eq!(discovery.pending_port, (!renderer_loaded).then_some(port));
            assert_eq!(discovery.complete, renderer_loaded);
            assert_eq!(snapshots[0], None);
            assert_eq!(snapshots.len(), if renderer_loaded { 2 } else { 1 });
            if renderer_loaded {
                assert_eq!(snapshots[1], Some(vec![port]));
            }
        }
    }

    #[tokio::test]
    async fn cdp_discovery_does_not_authorize_a_reused_pid_or_ambiguous_listener() {
        let port = 41823;
        let old = cdp_endpoint_test_processes();
        let mut replacement = old.clone();
        replacement[0].started_at = Some("2026-08-01T12:00:02+08:00".to_string());
        let discovery = discover_cdp_targets_with_snapshots(
            None,
            |ports| {
                futures::future::ready(WindowsCdpListenerSnapshot::parse(
                    ports.as_deref(),
                    Some("41823|127.0.0.1|41"),
                    Some(if ports.is_none() { &old } else { &replacement }),
                ))
            },
            |port, endpoint| {
                futures::future::ready(Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)]))
            },
        )
        .await;
        assert_eq!(discovery.attempted_ports, [port]);
        assert!(discovery.pages_by_port.is_empty());
        assert!(!discovery.complete);
        assert_eq!(discovery.pending_port, None);

        let discovery = discover_cdp_targets_with_snapshots(
            None,
            |_| {
                futures::future::ready(WindowsCdpListenerSnapshot::parse(
                    None,
                    Some("41823|127.0.0.1|41\n41823|::|90"),
                    Some(&old),
                ))
            },
            |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                panic!("an ambiguous listener cannot authorize even an HTTP request")
            },
        )
        .await;
        assert!(discovery.attempted_ports.is_empty());
        assert!(discovery.pages_by_port.is_empty());
        assert!(!discovery.complete);
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_bounds_native_snapshots_and_rechecks_endpoint_ownership() {
        let ports = [9229, 9230, 9231, 9232, 9233, 9234];
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let mut processes = cdp_endpoint_test_processes();
        let mut other_shell = processes[0].clone();
        other_shell.pid = 42;
        processes.push(other_shell);
        let mut snapshots = Vec::new();
        let requests = std::cell::RefCell::new(Vec::new());
        let discovery = discover_cdp_targets_with_snapshots(
            Some(&ports),
            |requested_ports| {
                let rows = if snapshots.is_empty() {
                    "9229|127.0.0.1|41\n9230|::1|41\n9231|127.0.0.1|43\n9232|127.0.0.1|41"
                } else {
                    "9229|127.0.0.1|41\n9230|::1|42"
                };
                let snapshot = WindowsCdpListenerSnapshot::parse(
                    requested_ports.as_deref(),
                    Some(rows),
                    Some(&processes),
                );
                snapshots.push(requested_ports);
                futures::future::ready(snapshot)
            },
            |port, endpoint| {
                requests.borrow_mut().push((port, endpoint));
                futures::future::ready(if port == 9232 {
                    Err("fixture HTTP timeout".to_string())
                } else {
                    Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)])
                })
            },
        )
        .await;

        assert_eq!(snapshots, [Some(ports.to_vec()), Some(vec![9229, 9230])]);
        assert_eq!(
            requests.into_inner(),
            [(9229, ipv4), (9230, ipv6), (9232, ipv4)]
        );
        assert_eq!(
            discovery.pages_by_port,
            [(9229, vec![cdp_endpoint_test_target(ipv4)])]
        );
        assert!(!discovery.complete);
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_rejects_unavailable_or_malformed_native_snapshots() {
        let ports = [DEFAULT_CODEX_DEBUG_PORT];
        let valid = format!("{}|127.0.0.1|41", ports[0]);
        let foreign = format!("{}|127.0.0.1|41", ports[0] + 1);
        let processes = cdp_endpoint_test_processes();
        for (invalid_rows, invalid_processes) in [
            (None, Some(processes.as_slice())),
            (Some(valid.as_str()), None),
            (Some("malformed row"), Some(processes.as_slice())),
            (Some(foreign.as_str()), Some(processes.as_slice())),
        ] {
            for fail_on_snapshot in [1, 2] {
                let mut snapshots = 0;
                let requests = std::cell::Cell::new(0);
                let discovery = discover_cdp_targets_with_snapshots(
                    Some(&ports),
                    |requested_ports| {
                        snapshots += 1;
                        let (rows, shells) = if snapshots == fail_on_snapshot {
                            (invalid_rows, invalid_processes)
                        } else {
                            (Some(valid.as_str()), Some(processes.as_slice()))
                        };
                        futures::future::ready(WindowsCdpListenerSnapshot::parse(
                            requested_ports.as_deref(),
                            rows,
                            shells,
                        ))
                    },
                    |_, endpoint| {
                        requests.set(requests.get() + 1);
                        futures::future::ready(Ok(vec![cdp_endpoint_test_target(endpoint)]))
                    },
                )
                .await;
                assert!(discovery.pages_by_port.is_empty());
                assert!(!discovery.complete);
                assert_eq!(snapshots, fail_on_snapshot);
                assert_eq!(requests.get(), fail_on_snapshot - 1);
            }
        }
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_distinguishes_empty_ports_from_a_failed_renderer_read() {
        let ports = [DEFAULT_CODEX_DEBUG_PORT];
        let listener = format!("{}|127.0.0.1|41", ports[0]);
        let processes = cdp_endpoint_test_processes();
        for (rows, complete) in [("", true), (listener.as_str(), false)] {
            let mut snapshots = 0;
            let requests = std::cell::Cell::new(0);
            let discovery = discover_cdp_targets_with_snapshots(
                Some(&ports),
                |requested_ports| {
                    snapshots += 1;
                    futures::future::ready(WindowsCdpListenerSnapshot::parse(
                        requested_ports.as_deref(),
                        Some(rows),
                        Some(&processes),
                    ))
                },
                |_, _| {
                    requests.set(requests.get() + 1);
                    futures::future::ready(Err("fixture HTTP timeout".to_string()))
                },
            )
            .await;
            assert!(discovery.pages_by_port.is_empty());
            assert_eq!(discovery.complete, complete);
            assert_eq!(snapshots, 1);
            assert_eq!(requests.get(), u32::from(!complete));
        }
    }

    #[test]
    fn cdp_endpoint_identity_rejects_serialized_origin_authority() {
        let target: CdpTarget = serde_json::from_value(json!({
            "id": "untrusted-json",
            "type": "page",
            "title": "Codex",
            "url": "app://-/index.html",
            "webSocketDebuggerUrl": "ws://[::1]:9229/devtools/page/1",
            "source_endpoint": "::1",
            "sourceEndpoint": "::1"
        }))
        .expect("parse a target with untrusted extra fields");
        assert_eq!(target.source_endpoint, None);
        assert!(pick_codex_page_targets_with_endpoint_identity(
            &[target],
            DEFAULT_CODEX_DEBUG_PORT,
            |_| panic!("unproven transport must not ask another endpoint for authority"),
        )
        .is_err());
    }

    #[test]
    fn cdp_endpoint_identity_binds_websocket_to_its_http_origin() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (origin, socket) in [(ipv4, ipv6), (ipv6, ipv4)] {
            let mut target = cdp_endpoint_test_target(socket);
            target.source_endpoint = Some(origin);
            assert!(pick_codex_page_targets_with_endpoint_identity(
                &[target],
                DEFAULT_CODEX_DEBUG_PORT,
                |_| panic!("a different WebSocket address cannot borrow origin authority"),
            )
            .is_err());
        }
        for endpoint in [ipv4, ipv6] {
            let targets = [cdp_endpoint_test_target(endpoint)];
            let accepted = pick_codex_page_targets_with_endpoint_identity(
                &targets,
                DEFAULT_CODEX_DEBUG_PORT,
                |actual| actual == endpoint,
            )
            .expect("exact verified loopback transport");
            assert_eq!(accepted, targets);
        }
    }

    #[test]
    fn cdp_endpoint_identity_never_borrows_other_loopback_family_ownership() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let targets = [
            cdp_endpoint_test_target(ipv4),
            cdp_endpoint_test_target(ipv6),
        ];
        for verified_endpoint in [ipv4, ipv6] {
            let accepted = pick_codex_page_targets_with_endpoint_identity(
                &targets,
                DEFAULT_CODEX_DEBUG_PORT,
                |actual| actual == verified_endpoint,
            )
            .expect("only the independently verified endpoint is eligible");
            assert_eq!(accepted.len(), 1);
            assert_eq!(accepted[0].source_endpoint, Some(verified_endpoint));
        }
        assert!(pick_codex_page_targets_with_endpoint_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            |_| false,
        )
        .is_err());
    }

    #[test]
    fn cdp_endpoint_identity_scopes_unknown_owners_to_their_covering_address() {
        let processes = cdp_endpoint_test_processes();
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (listeners, accepted, rejected) in [
            ("127.0.0.1|99\n::1|41", ipv6, ipv4),
            ("127.0.0.1|41\n::1|99", ipv4, ipv6),
        ] {
            assert!(cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                accepted,
            ));
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                rejected,
            ));
        }
    }

    #[test]
    fn cdp_endpoint_identity_listener_coverage_includes_wildcards_and_mapped_ipv4() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (listener, covers_ipv4, covers_ipv6) in [
            ("127.0.0.1", true, false),
            ("::1", false, true),
            ("0.0.0.0", true, false),
            ("::", true, true),
            ("::ffff:127.0.0.1", true, false),
            ("::ffff:0.0.0.0", true, false),
            ("127.0.0.2", false, false),
            ("192.0.2.1", false, false),
        ] {
            let listener = listener.parse().expect("test listener IP");
            assert_eq!(
                cdp_listener_address_covers_endpoint(listener, ipv4),
                covers_ipv4,
                "IPv4 listener coverage for {listener}",
            );
            assert_eq!(
                cdp_listener_address_covers_endpoint(listener, ipv6),
                covers_ipv6,
                "IPv6 listener coverage for {listener}",
            );
        }
    }

    #[test]
    fn cdp_endpoint_identity_rejects_any_unknown_covering_listener() {
        let processes = cdp_endpoint_test_processes();
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (endpoint, listeners) in [
            (ipv4, "127.0.0.1|41\n127.0.0.1|99"),
            (ipv4, "127.0.0.1|41\n0.0.0.0|99"),
            (ipv4, "127.0.0.1|41\n::|99"),
            (ipv4, "127.0.0.1|41\n::ffff:127.0.0.1|99"),
            (ipv4, "127.0.0.1|41\n::ffff:0.0.0.0|99"),
            (ipv6, "::1|41\n::1|99"),
            (ipv6, "::1|41\n::|99"),
        ] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                endpoint,
            ));
        }
        for (endpoint, listeners) in [
            (ipv4, "127.0.0.1|41\n0.0.0.0|41\n::|41"),
            (ipv6, "::1|41\n::|41"),
        ] {
            assert!(cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                endpoint,
            ));
        }
    }

    #[test]
    fn cdp_endpoint_identity_keeps_missing_and_malformed_queries_fail_closed() {
        let processes = cdp_endpoint_test_processes();
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for listeners in [
            None,
            Some(""),
            Some("41"),
            Some("::1|0"),
            Some("::1|unknown"),
            Some("not-an-address|41"),
            Some("::1|41\nmalformed"),
            Some("127.0.0.1|41"),
        ] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                listeners,
                Some(&processes),
                ipv6,
            ));
        }
        for processes in [None, Some([].as_slice())] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some("::1|41"),
                processes,
                ipv6,
            ));
        }
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_discovery_falls_back_without_contacting_unknown_ipv4() {
        let processes = cdp_endpoint_test_processes();
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let requests = std::cell::RefCell::new(Vec::new());
        let selected = list_cdp_targets_with_endpoint_checks(
            DEFAULT_CODEX_DEBUG_PORT,
            |endpoint| {
                futures::future::ready(cdp_endpoint_listener_queries_verify_codex_shell(
                    Some("127.0.0.1|99\n::1|41"),
                    Some(&processes),
                    endpoint,
                ))
            },
            |endpoint| {
                requests.borrow_mut().push(endpoint);
                let mut target = cdp_endpoint_test_target(endpoint);
                target.source_endpoint = None;
                futures::future::ready(Ok(vec![target]))
            },
        )
        .await
        .expect("independently verified IPv6 is discoverable");
        assert_eq!(*requests.borrow(), vec![ipv6]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source_endpoint, Some(ipv6));
        assert_eq!(
            cdp_websocket_endpoint(
                selected[0].web_socket_debugger_url.as_deref().unwrap(),
                DEFAULT_CODEX_DEBUG_PORT,
            ),
            Some(ipv6),
        );
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_discovery_rejects_cross_address_websockets_before_fallback() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let requests = std::cell::RefCell::new(Vec::new());
        let selected = list_cdp_targets_with_endpoint_checks(
            DEFAULT_CODEX_DEBUG_PORT,
            |_| futures::future::ready(true),
            |endpoint| {
                requests.borrow_mut().push(endpoint);
                // The IPv4 response cannot redirect authority to its IPv6 WebSocket.
                futures::future::ready(Ok(vec![cdp_endpoint_test_target(ipv6)]))
            },
        )
        .await
        .expect("only the independently queried matching IPv6 response is accepted");
        assert_eq!(*requests.borrow(), vec![ipv4, ipv6]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source_endpoint, Some(ipv6));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cdp_endpoint_identity_listener_query_rejects_partial_native_results() {
        use std::os::windows::process::CommandExt;
        let query = codex_cdp_listener_query_script(DEFAULT_CODEX_DEBUG_PORT);
        for (error_category, emit_row, successful) in [
            ("PermissionDenied", true, false),
            ("InvalidOperation", true, false),
            ("ObjectNotFound", true, false),
            ("ObjectNotFound", false, true),
        ] {
            // Shadow the command: this test never inspects the real host ports.
            let row = if emit_row {
                "[pscustomobject]@{ LocalAddress = '::1'; OwningProcess = 41 }"
            } else {
                ""
            };
            let mock = format!(
                r#"
function Get-NetTCPConnection {{
    [CmdletBinding()]
    param([string]$State, [int]$LocalPort)
    if ($State -ne 'Listen' -or $LocalPort -ne {DEFAULT_CODEX_DEBUG_PORT}) {{ throw 'unexpected_query_scope' }}
    {row}
    Write-Error -Message 'fixture_query_error' -Category {error_category}
}}
{query}
"#
            );
            let output = crate::powershell::command()
                .args(["-NoProfile", "-NonInteractive", "-Command", &mock])
                .creation_flags(0x08000000)
                .output()
                .expect("run mocked listener query");
            assert_eq!(output.status.success(), successful, "{error_category}");
            if !successful {
                assert!(
                    output.stdout.is_empty(),
                    "a partial native snapshot cannot emit authorization rows",
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn guardian_cdp_discovery_filters_ports_after_checking_native_query_errors() {
        use std::os::windows::process::CommandExt;
        let query = codex_cdp_listener_snapshot_query_script(Some(&[9229, 9230]));
        for (rows, error, expected) in [
            ("$matching; $outside", "", Some("9229|::1|41")),
            (
                "$outside",
                "Write-Error -Message 'fixture_query_error' -Category ObjectNotFound",
                None,
            ),
        ] {
            let mock = format!(
                r#"
function Get-NetTCPConnection {{
    [CmdletBinding()]
    param([string]$State)
    if ($State -ne 'Listen') {{ throw 'unexpected_query_scope' }}
    $matching = [pscustomobject]@{{ LocalPort = 9229; LocalAddress = '::1'; OwningProcess = 41 }}
    $outside = [pscustomobject]@{{ LocalPort = 12345; LocalAddress = '127.0.0.1'; OwningProcess = 42 }}
    {rows}
    {error}
}}
{query}
"#
            );
            let output = crate::powershell::command()
                .args(["-NoProfile", "-NonInteractive", "-Command", &mock])
                .creation_flags(0x08000000)
                .output()
                .expect("run mocked batched listener query");
            assert_eq!(output.status.success(), expected.is_some());
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected.unwrap_or("")
            );
        }
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_http_client_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind owned redirect fixture");
        let address = listener.local_addr().expect("redirect fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept owned HTTP request");
            let mut request = [0; 2048];
            stream
                .read(&mut request)
                .await
                .expect("read HTTP fixture request");
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{address}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("return redirect");
        });
        let response = codex_cdp_http_client()
            .expect("production CDP HTTP client")
            .get(format!("http://{address}/json"))
            .send()
            .await
            .expect("return the original response without following it");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        server.await.expect("owned redirect fixture stopped");
    }

    #[test]
    fn renderer_failure_message_distinguishes_detected_cdp_target_from_missing_port() {
        let reachable = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            pages_by_port: vec![(
                9229,
                vec![cdp_endpoint_test_target(CDP_LOOPBACK_ENDPOINTS[0])],
            )],
            complete: true,
            ..Default::default()
        });
        assert!(reachable.contains("renderer target detected on a CDP port"));
        assert!(reachable.contains("Retry the renderer compatibility check"));
        assert!(!reachable.contains("Fully quit Codex"));

        let pending = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            pending_port: Some(41823),
            ..Default::default()
        });
        assert!(pending.contains("renderer is still connecting"));
        assert!(!pending.contains("Fully quit Codex"));

        let unknown = codex_renderer_injection_failure_message(&CodexCdpDiscovery::default());
        assert!(unknown.contains("could not verify"));
        assert!(!unknown.contains("Fully quit Codex"));

        let missing = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            complete: true,
            ..Default::default()
        });
        assert!(missing.contains("without an injectable CDP port"));
        assert!(missing.contains("Fully quit Codex"));
    }

    #[test]
    fn windows_codex_package_candidates_cover_known_desktop_layouts() {
        let root = PathBuf::from(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.608.1.0_x64__id");
        let candidates = windows_codex_package_executable_candidates(&root);

        assert!(candidates.contains(&root.join("app").join("ChatGPT.exe")));
        assert!(candidates.contains(&root.join("app").join("Codex.exe")));
        assert!(candidates.contains(&root.join("app").join("resources").join("Codex.exe")));
        assert!(!candidates.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "codex.exe")
        }));
    }

    /// 验证 Appx manifest 里的新版 `ChatGPT.exe` 与旧版 `Codex.exe` 都会进入候选。
    #[test]
    fn appx_manifest_candidates_use_declared_desktop_executable() {
        let package_dir = tempfile::tempdir().expect("create appx package temp dir");
        std::fs::write(
            package_dir.path().join("AppxManifest.xml"),
            r#"
<Package>
  <Applications>
    <Application Id="UnifiedApp" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication" />
    <Application Id="App" Executable="app/bin/Codex.exe" EntryPoint="Windows.FullTrustApplication" />
    <Application Id="Cli" Executable="app/resources/codex.exe" EntryPoint="Windows.FullTrustApplication" />
  </Applications>
</Package>
"#,
        )
        .expect("write appx manifest");

        let candidates = windows_codex_package_executable_candidates(package_dir.path());

        assert_eq!(candidates[0], package_dir.path().join(r"app\ChatGPT.exe"));
        assert!(candidates.contains(&package_dir.path().join(r"app\bin\Codex.exe")));
        assert!(!candidates.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "codex.exe")
        }));
    }

    /// 验证 MSIX/Appx 包名版本解析兼容稳定版和预览版包名。
    #[test]
    fn codex_desktop_version_sort_keys_parse_package_and_appx_versions() {
        assert_eq!(
            version_tuple_from_package_name("OpenAI.Codex_26.623.141536.0_x64__2p2nqsd0c76g0"),
            vec![26, 623, 141536, 0]
        );
        assert_eq!(
            version_tuple_from_package_name("OpenAI.Codex.Preview_27.1.2.3_x64__2p2nqsd0c76g0"),
            vec![27, 1, 2, 3]
        );
        assert_eq!(
            version_tuple_from_text("26.623.141536.0"),
            vec![26, 623, 141536, 0]
        );
        assert!(version_tuple_from_package_name("Other.Package.Without.Version").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn powershell_timeout_terminates_and_reaps_stalled_child() {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let mut command = crate::powershell::command();
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .creation_flags(CREATE_NO_WINDOW);

        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, Duration::from_secs(1));

        assert!(output.is_none(), "stalled PowerShell should time out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed-out PowerShell child must be terminated and reaped promptly"
        );
    }

    // These fixtures exercise child liveness without enumerating host processes,
    // opening a provider connection, or relying on PowerShell startup timing.
    const NATIVE_QUERY_TEST_CHILD_ENV: &str = "CC_SWITCH_NATIVE_QUERY_TEST_CHILD";

    fn native_query_test_child(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "codex_desktop::tests::native_query_child_fixture",
                "--nocapture",
            ])
            .env(NATIVE_QUERY_TEST_CHILD_ENV, mode);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command
    }

    #[test]
    fn native_query_child_fixture() {
        match std::env::var(NATIVE_QUERY_TEST_CHILD_ENV).as_deref() {
            Ok("stall") => std::thread::sleep(Duration::from_secs(30)),
            Ok("output") => {
                use std::io::Write;
                std::io::stdout()
                    .write_all(b"native-query-stdout")
                    .expect("fixture stdout");
                std::io::stderr()
                    .write_all(b"native-query-stderr")
                    .expect("fixture stderr");
            }
            _ => {}
        }
    }

    #[test]
    fn native_query_output_runner_bounds_a_stalled_test_child() {
        let mut command = native_query_test_child("stall");
        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, Duration::from_millis(200));
        assert!(output.is_none(), "a stalled native child must fail closed");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stalled child cleanup must not block subsequent guardian checks"
        );
    }

    #[test]
    fn native_query_output_runner_preserves_both_output_streams() {
        let mut command = native_query_test_child("output");
        let output = command_output_with_timeout(&mut command, CODEX_NATIVE_QUERY_TIMEOUT)
            .expect("fixture child should finish within the native query budget");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("native-query-stdout"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("native-query-stderr"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_query_wait_does_not_block_the_guardian_executor() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let query = tokio::spawn(run_codex_native_query(move || {
            let _ = started_tx.send(());
            // Even a regressed inline execution is bounded so this test cannot hang.
            release_rx.recv_timeout(Duration::from_secs(2)).is_ok()
        }));
        started_rx.await.expect("native query started");
        assert!(
            !query.is_finished(),
            "the current-thread executor must run while a native query is waiting"
        );
        release_tx.send(()).expect("native query is still waiting");
        assert_eq!(query.await.expect("native query task"), Some(true));
    }

    /// 验证只接受平台 Desktop shell，避免把 CLI/app-server `codex` 用于 renderer 解锁。
    #[test]
    fn codex_desktop_executable_validation_rejects_cli_launcher() {
        let desktop_dir = tempfile::tempdir().expect("create desktop temp dir");
        let desktop = write_desktop_test_executable(desktop_dir.path());
        let resolved = canonical_codex_desktop_executable_path(&desktop)
            .expect("platform Desktop executable should be accepted");
        assert!(resolved.ends_with(desktop_test_executable_name()));

        let cli_dir = tempfile::tempdir().expect("create cli temp dir");
        let cli = cli_dir.path().join(cli_test_executable_name());
        std::fs::write(&cli, "").expect("write cli exe");
        let error = canonical_codex_desktop_executable_path(&cli)
            .expect_err("lowercase CLI codex should be rejected");
        assert!(error.contains("not Codex Desktop"));
    }

    /// 验证新版通用壳只有位于 OpenAI.Codex 包目录时才会被接入 Codex 修复链路。
    #[cfg(target_os = "windows")]
    #[test]
    fn unified_chatgpt_shell_requires_codex_msix_ancestor() {
        let package_dir = tempfile::tempdir().expect("create windows apps temp dir");
        let package_root = package_dir
            .path()
            .join("OpenAI.Codex_26.707.3748.0_x64__2p2nqsd0c76g0");
        let shell = package_root.join("app").join("ChatGPT.exe");
        std::fs::create_dir_all(shell.parent().expect("unified shell parent"))
            .expect("create unified shell parent");
        std::fs::write(&shell, "").expect("write unified shell");

        let resolved = canonical_codex_desktop_executable_path(&shell)
            .expect("OpenAI.Codex unified shell should be accepted");
        assert!(resolved.ends_with(Path::new("app").join("ChatGPT.exe")));

        let unrelated = package_dir.path().join("ChatGPT.exe");
        std::fs::write(&unrelated, "").expect("write unrelated ChatGPT shell");
        assert!(canonical_codex_desktop_executable_path(&unrelated).is_err());
    }

    /// 验证运行中进程探测也按可执行文件名精确区分 Desktop 和小写 app-server。
    #[cfg(target_os = "windows")]
    #[test]
    fn codex_main_process_probe_filters_cli_launcher_name_case() {
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("$ErrorActionPreference = 'Stop'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("$legacyCodex = $leaf -ceq 'Codex.exe'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("Name = 'ChatGPT.exe'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("OpenAI\\.Codex"));
        assert!(!DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains(" -ieq 'Codex.exe'"));
    }

    #[test]
    fn windows_codex_main_process_probe_distinguishes_absence_from_query_failure() {
        let executable = r"C:\Codex\Codex.exe";
        assert_eq!(
            parse_windows_codex_main_process_output(true, executable.as_bytes()),
            Ok(Some(PathBuf::from(executable)))
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"\r\n"),
            Ok(None)
        );
        assert_eq!(parse_windows_codex_main_process_output(false, b""), Err(()));
        assert_eq!(
            parse_windows_codex_main_process_output(false, executable.as_bytes()),
            Err(())
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"\xff"),
            Err(())
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"unexpected\r\nmultiple lines"),
            Err(())
        );
    }

    /// 验证已确认的 Desktop 路径能写入状态文件并再次读回。
    #[test]
    fn remembered_codex_desktop_executable_round_trips_confirmed_path() {
        let desktop_dir = tempfile::tempdir().expect("create confirmed desktop temp dir");
        let desktop = write_desktop_test_executable(desktop_dir.path());
        let state_dir = tempfile::tempdir().expect("create state temp dir");
        let state_path = state_dir
            .path()
            .join(REMEMBERED_CODEX_DESKTOP_EXECUTABLE_FILENAME);

        let remembered = remember_codex_desktop_executable_at(&state_path, &desktop)
            .expect("remember confirmed desktop path");
        let loaded = read_remembered_codex_desktop_executable_from(&state_path)
            .expect("read remembered desktop path");

        assert_eq!(loaded, remembered);
        assert!(loaded.ends_with(desktop_test_executable_name()));
    }

    /// 旧 Codex.app 和统一 ChatGPT.app 都必须按 bundle 元数据解析主程序，不能硬编码壳名称。
    #[test]
    fn macos_codex_bundle_metadata_accepts_legacy_and_unified_shells() {
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/Codex.app"),
                "com.openai.codex",
                "Codex",
            ),
            Some(PathBuf::from(
                "/Applications/Codex.app/Contents/MacOS/Codex"
            ))
        );
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.codex",
                "ChatGPT",
            ),
            Some(PathBuf::from(
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            ))
        );
    }

    /// 独立 ChatGPT 即使目录和主程序同名，也不能进入 Codex Desktop/CDP 链路。
    #[test]
    fn macos_chatgpt_bundle_rejects_non_codex_identity_and_unsafe_executable_names() {
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.chat",
                "ChatGPT",
            ),
            None
        );
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.codex",
                "../Codex",
            ),
            None
        );
    }

    /// 反查 bundle 时兼容两代包装，但拒绝 Framework 内部 Service.app 和无关应用。
    #[test]
    fn macos_codex_bundle_ancestor_accepts_only_supported_top_level_shells() {
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new("/Applications/Codex.app/Contents/MacOS/Codex")),
            Some(PathBuf::from("/Applications/Codex.app"))
        );
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new(
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            )),
            Some(PathBuf::from("/Applications/ChatGPT.app"))
        );
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new("/Applications/Other.app/Contents/MacOS/Other")),
            None
        );
    }

    /// Spotlight 不可用时也必须从系统和用户 Applications 目录发现统一壳。
    #[test]
    fn macos_common_candidates_include_legacy_and_unified_bundles() {
        let candidates = macos_codex_common_bundle_candidates();
        assert!(candidates.contains(&PathBuf::from("/Applications/Codex.app")));
        assert!(candidates.contains(&PathBuf::from("/Applications/ChatGPT.app")));
        if let Some(home) = std::env::var_os("HOME") {
            let applications = PathBuf::from(home).join("Applications");
            assert!(candidates.contains(&applications.join("Codex.app")));
            assert!(candidates.contains(&applications.join("ChatGPT.app")));
        }
    }

    /// 验证 Linux desktop entry 只提取绝对路径 Exec，忽略包装命令。
    #[test]
    fn linux_desktop_entry_exec_parser_keeps_absolute_exec_paths() {
        let values = linux_desktop_entry_exec_values(
            "Name=Codex\nExec=/opt/Codex/Codex --no-sandbox %U\nExec=flatpak run com.openai.Codex\n",
        );
        assert_eq!(values, vec!["/opt/Codex/Codex"]);
    }

    #[test]
    fn default_cdp_port_waits_for_positive_codex_page_identity() {
        let targets = vec![CdpTarget {
            id: "codex-page".to_string(),
            target_type: "page".to_string(),
            title: String::new(),
            url: String::new(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
    }

    #[test]
    fn default_cdp_port_rejects_non_codex_electron_pages() {
        let targets = vec![CdpTarget {
            id: "other-app".to_string(),
            target_type: "page".to_string(),
            title: "Other Electron App".to_string(),
            url: "app://other/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];
        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
        assert!(pick_codex_page_targets(&targets, 9222).is_err());
    }

    #[test]
    fn packaged_codex_shell_url_is_accepted_even_when_task_title_has_no_codex_marker() {
        let targets = vec![CdpTarget {
            id: "codex-task".to_string(),
            target_type: "page".to_string(),
            title: "Fix production payment blockers".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            false
        )
        .is_err());
        let picked = pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            true,
        )
        .expect("the packaged Codex renderer target should be recognized");
        assert_eq!(picked[0].id, "codex-task");
    }

    #[test]
    fn packaged_shell_url_needs_verified_listener_on_shared_cdp_ports() {
        for url in ["app://-/index.html", "app://-/"] {
            let target = CdpTarget {
                id: "generic-shell".to_string(),
                target_type: "page".to_string(),
                title: "Other Electron App".to_string(),
                url: url.to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            };
            assert!(!target_matches_codex_desktop(&target, false));
            assert!(target_matches_codex_desktop(&target, true));
        }
    }

    #[test]
    fn cdp_listener_identity_requires_matching_verified_shell_pid() {
        let shell = crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: None,
            command_line: None,
            started_at: None,
            is_app_server: false,
        };
        let app_server = crate::commands::CodexAppServerProcessDiagnostics {
            pid: 42,
            is_app_server: true,
            ..shell.clone()
        };
        let processes = [shell, app_server];
        assert!(cdp_listener_belongs_to_verified_codex_shell(
            &[41],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[42],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[99],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[41, 99],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(&[41], &[]));
    }

    #[test]
    fn generic_shell_target_requires_successful_owner_queries_even_with_declared_port() {
        let target = CdpTarget {
            id: "generic-shell".to_string(),
            target_type: "page".to_string(),
            title: "Active task".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        };
        let processes = [crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: None,
            command_line: Some(r#""ChatGPT.exe" --remote-debugging-port=9229"#.to_string()),
            started_at: None,
            is_app_server: false,
        }];

        for listener_output in [
            None,
            Some(""),
            Some("not-a-pid"),
            Some("99"),
            Some("41\n99"),
        ] {
            let verified = cdp_listener_queries_verify_codex_shell(
                listener_output,
                Some(processes.as_slice()),
            );
            assert!(
                !verified,
                "owner evidence must fail closed: {listener_output:?}"
            );
            assert!(pick_codex_page_targets_with_listener_identity(
                std::slice::from_ref(&target),
                DEFAULT_CODEX_DEBUG_PORT,
                verified,
            )
            .is_err());
        }
        assert!(!cdp_listener_queries_verify_codex_shell(Some("41"), None));

        let verified =
            cdp_listener_queries_verify_codex_shell(Some("41"), Some(processes.as_slice()));
        assert!(verified);
        assert!(pick_codex_page_targets_with_listener_identity(
            &[target],
            DEFAULT_CODEX_DEBUG_PORT,
            verified,
        )
        .is_ok());
    }

    #[test]
    fn cdp_listener_pid_parser_rejects_invalid_and_zero_process_ids() {
        assert_eq!(
            parse_cdp_listener_process_ids("41\np42\np42\np0\n-7\nnot-a-pid\n"),
            vec![41, 42]
        );
    }

    #[test]
    fn cdp_ports_never_treat_codex_web_pages_as_desktop_renderers() {
        for url in [
            "https://example.org/codex",
            "http://localhost:3000/codex",
            "chrome://newtab/",
        ] {
            let targets = vec![CdpTarget {
                id: "browser-page".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: url.to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            }];
            assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
            assert!(pick_codex_page_targets(&targets, 9222).is_err());
        }
    }

    #[test]
    fn codex_cdp_port_injects_all_matching_pages() {
        let targets = vec![
            CdpTarget {
                id: "codex-main".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/index.html".to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            },
            CdpTarget {
                id: "codex-dialog".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/dialog.html".to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/2".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            },
        ];

        let picked = pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            true,
        )
        .expect("all Codex targets should be injectable");
        assert_eq!(
            picked
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>(),
            vec!["codex-main", "codex-dialog"]
        );
    }
}
