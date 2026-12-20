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
use crate::process_identity::{process_identity, ProcessIdentity};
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
const CODEX_DESKTOP_LAUNCH_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(15);
static CODEX_DESKTOP_LAUNCH_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);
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

/// Apply the compatibility layer to renderer targets found by the observer.
pub(crate) async fn repair_running_codex_model_picker(
    discovery: &CodexCdpDiscovery,
) -> Result<CodexModelPickerUnlockResult, String> {
    if discovery.page_port().is_none() {
        let message = if discovery.complete && discovery.pending_port.is_none() {
            "No Codex Desktop renderer is available."
        } else {
            codex_renderer_injection_failure_message(discovery)
        };
        return Err(message.to_string());
    }

    let (catalog, catalog_released) =
        resolve_codex_model_picker_catalog(load_cc_switch_model_catalog_projection_outcome())?;
    try_inject_on_discovered_targets(&catalog, discovery, catalog_released, None)
        .await
        .ok_or_else(|| codex_renderer_injection_failure_message(discovery).to_string())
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

    let executable = run_codex_native_query(move || {
        let executable =
            resolve_codex_executable().ok_or_else(codex_desktop_executable_not_found_message)?;
        launch_codex_with_debug_port(&executable, launch_port)?;
        Ok::<_, String>(executable)
    })
    .await
    .ok_or_else(|| "Codex Desktop launch could not complete.".to_string())??;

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
    listener_pids_by_port: HashMap<u16, Vec<u32>>,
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
                if read_listener(port).await == Ok(Some(owners.clone())) {
                    discovery.listener_pids_by_port.insert(port, owners);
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
            .and_then(|endpoint| {
                let owners = before_http.verified_owners(*port, endpoint)?;
                (after_http.verified_owners(*port, endpoint).as_ref() == Some(&owners))
                    .then_some(owners)
            });
        if let Some(owners) = verified {
            discovery
                .listener_pids_by_port
                .insert(*port, owners.into_iter().map(|(pid, _, _)| pid).collect());
            true
        } else {
            discovery.complete = false;
            false
        }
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
              // `pending` can describe native-owner discovery while every
              // picker query has already succeeded. Only report pending
              // queries when the query diagnostics contain pending observers.
              if (pickerDiagnostics.pendingObserverCount > 0)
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

async fn evaluate_cdp_expression_before_commit(
    websocket_url: &str,
    expression: &str,
    await_promise: bool,
    authorize: &(impl Fn(bool) -> bool + Sync),
) -> Result<Option<Value>, String> {
    if !authorize(false) {
        return Ok(None);
    }
    let mut session = connect_cdp_runtime(websocket_url).await?;
    if !authorize(false) {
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
pub struct CodexSummarizeRestartResult {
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
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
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
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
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

#[derive(Clone, Copy)]
pub(crate) enum CodexContinuationStage {
    Ticket,
    Reservation,
    DesktopDiscovery,
    Preparation,
    LoadConfirmation,
    FinalRead,
    Authorization,
    CommitAcknowledgement,
}

impl CodexContinuationStage {
    pub(crate) fn log_label(self) -> &'static str {
        match self {
            Self::Ticket => "ticket",
            Self::Reservation => "reservation",
            Self::DesktopDiscovery => "desktop_discovery",
            Self::Preparation => "preparation",
            Self::LoadConfirmation => "load_confirmation",
            Self::FinalRead => "final_read",
            Self::Authorization => "authorization",
            Self::CommitAcknowledgement => "commit_acknowledgement",
        }
    }
}

pub(crate) struct CodexContinuationDispatch<'a> {
    pub(crate) authorize: &'a (dyn Fn(bool) -> bool + Send + Sync),
    pub(crate) stage: &'a mut CodexContinuationStage,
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

#[derive(Debug)]
pub(crate) struct CodexShutdownDesktopActivity {
    pub(crate) complete: bool,
    pub(crate) active: bool,
    pub(crate) all_threads_terminal: bool,
    pub(crate) pending_work: bool,
    pub(crate) failed_turns: Vec<(String, String)>,
    pub(crate) observed_threads: usize,
    pub(crate) terminal_failures: usize,
    pub(crate) revision: String,
    pub(crate) verified_desktops: Vec<ProcessIdentity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexShutdownRendererActivity {
    complete: bool,
    active: bool,
    all_threads_terminal: bool,
    pending_work: bool,
    observed_threads: usize,
    terminal_failures: usize,
    latest_heads: Vec<(String, Option<String>, Option<String>, bool)>,
    revision: String,
}

/// A short renderer admission lease owned by the final shutdown sample.
/// Dropping a canceled or completed sample releases every contacted renderer.
pub(crate) struct CodexShutdownDesktopHandoff {
    token: String,
    sockets: Vec<String>,
}

impl CodexShutdownDesktopHandoff {
    pub(crate) fn new() -> Self {
        Self {
            token: Uuid::new_v4().simple().to_string(),
            sockets: Vec::new(),
        }
    }

    pub(crate) fn confirm(&self) -> bool {
        let script = codex_continuation_bridge_script(
            "confirmCodexShutdownHandoff",
            &serde_json::json!(self.token).to_string(),
        );
        self.sockets.iter().all(|socket| {
            let evaluation = tauri::async_runtime::block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    evaluate_cdp_expression_with_options(socket, &script, false, &|_| true),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
            });
            evaluation
                .as_ref()
                .and_then(|value| value.pointer("/result/exceptionDetails"))
                .is_none()
                && evaluation
                    .as_ref()
                    .and_then(|value| value.pointer("/result/result/value/confirmed"))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
    }
}

impl Drop for CodexShutdownDesktopHandoff {
    fn drop(&mut self) {
        let script = codex_continuation_bridge_script(
            "releaseCodexShutdownHandoff",
            &serde_json::json!(self.token).to_string(),
        );
        for socket in std::mem::take(&mut self.sockets) {
            let script = script.clone();
            tauri::async_runtime::spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    evaluate_cdp_expression_with_options(&socket, &script, false, &|_| true),
                )
                .await;
            });
        }
    }
}

async fn codex_shutdown_verified_desktops(
    discovery: &CodexCdpDiscovery,
) -> Option<Vec<ProcessIdentity>> {
    let owners = discovery
        .listener_pids_by_port
        .values()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    if !discovery.complete || owners.is_empty() || owners.len() > 32 {
        return None;
    }
    run_codex_native_query(move || {
        owners
            .into_iter()
            .map(|pid| {
                let identity = process_identity(pid)?;
                (identity.started_at_ticks != 0
                    && is_codex_desktop_executable_path(Path::new(&identity.executable_path)))
                .then_some(identity)
            })
            .collect::<Option<Vec<_>>>()
    })
    .await?
}

fn codex_shutdown_renderer_targets(discovery: &CodexCdpDiscovery) -> Vec<(&str, &str)> {
    let mut targets: Vec<_> = discovery
        .pages_by_port
        .iter()
        .flat_map(|(_, pages)| pages)
        .filter_map(|page| Some((page.id.as_str(), page.web_socket_debugger_url.as_deref()?)))
        .collect();
    targets.sort_unstable();
    targets
}

/// Read the loaded threads and exact recovery references on every verified
/// renderer. Missing or changing provenance leaves Desktop activity unknown.
pub(crate) async fn codex_shutdown_desktop_activity(
    recovery_thread_ids: &[String],
    handoff: Option<&mut CodexShutdownDesktopHandoff>,
) -> Option<CodexShutdownDesktopActivity> {
    if recovery_thread_ids.len() > 256
        || !recovery_thread_ids
            .iter()
            .all(|id| valid_continuation_identifier(id))
    {
        return None;
    }
    let discovery = discover_codex_page_targets().await;
    let targets = codex_shutdown_renderer_targets(&discovery);
    if targets.is_empty() || targets.len() > 32 {
        return None;
    }
    let verified_desktops = codex_shutdown_verified_desktops(&discovery).await?;
    let handoff_token = handoff.map(|handoff| {
        // Record targets before sending so timeout/cancellation releases even a
        // renderer whose acquisition response never reaches this process.
        handoff.sockets = targets
            .iter()
            .map(|(_, socket)| (*socket).to_string())
            .collect();
        handoff.token.clone()
    });
    let references = if let Some(token) = handoff_token.as_ref() {
        serde_json::json!({ "recoveryThreadIds": recovery_thread_ids, "handoffToken": token })
            .to_string()
    } else {
        serde_json::to_string(recovery_thread_ids).ok()?
    };
    let script = codex_continuation_bridge_script("collectCodexShutdownActivity", &references);
    let reports = futures::future::try_join_all(targets.iter().map(|&(_, socket)| {
        let script = &script;
        let handoff_token = &handoff_token;
        async move {
            let evaluation = evaluate_cdp_expression_with_options(socket, script, true, &|_| true)
                .await?
                .ok_or("Codex shutdown activity is unavailable")?;
            if evaluation.pointer("/result/exceptionDetails").is_some() {
                return Err("Codex shutdown activity evaluation failed".to_string());
            }
            if let Some(token) = handoff_token {
                if evaluation
                    .pointer("/result/result/value/handoffToken")
                    .and_then(Value::as_str)
                    != Some(token.as_str())
                {
                    return Err("Codex shutdown admission could not be reserved".to_string());
                }
            }
            evaluation
                .pointer("/result/result/value")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .ok_or_else(|| "Codex shutdown activity receipt is unavailable".to_string())
        }
    }))
    .await
    .ok()?;

    let after = discover_codex_page_targets().await;
    if targets != codex_shutdown_renderer_targets(&after)
        || discovery.listener_pids_by_port != after.listener_pids_by_port
        || verified_desktops != codex_shutdown_verified_desktops(&after).await?
    {
        return None;
    }
    merge_codex_shutdown_renderer_activity(
        &targets,
        reports,
        verified_desktops,
        recovery_thread_ids,
    )
}

fn merge_codex_shutdown_renderer_activity(
    targets: &[(&str, &str)],
    reports: Vec<CodexShutdownRendererActivity>,
    verified_desktops: Vec<ProcessIdentity>,
    recovery_thread_ids: &[String],
) -> Option<CodexShutdownDesktopActivity> {
    if targets.is_empty() || reports.len() != targets.len() || verified_desktops.is_empty() {
        return None;
    }
    let complete = reports.iter().all(|report| report.complete);
    let mut result = CodexShutdownDesktopActivity {
        complete,
        active: reports.iter().any(|report| report.active),
        all_threads_terminal: false,
        pending_work: reports.iter().any(|report| report.pending_work),
        failed_turns: Vec::new(),
        observed_threads: 0,
        terminal_failures: 0,
        revision: String::new(),
        verified_desktops,
    };
    if !complete {
        return Some(result);
    }

    let mut thread_heads = std::collections::BTreeMap::new();
    let mut revisions = Vec::with_capacity(reports.len());
    let mut observed_threads = None;
    let mut all_threads_terminal = None;
    let mut terminal_failures = None;
    let recovery_thread_ids: HashSet<_> = recovery_thread_ids.iter().map(String::as_str).collect();
    for report in reports {
        if report.revision.is_empty() || report.revision.len() > 128 {
            return None;
        }
        revisions.push(report.revision);
        for (slot, value) in [
            (&mut observed_threads, report.observed_threads),
            (
                &mut all_threads_terminal,
                report.all_threads_terminal as usize,
            ),
            (&mut terminal_failures, report.terminal_failures),
        ] {
            if let Some(prior) = *slot {
                if prior != value {
                    result.complete = false;
                    return Some(result);
                }
            } else {
                *slot = Some(value);
            }
        }
        result.pending_work |= report.pending_work || report.active;
        if !recovery_thread_ids.is_empty() {
            let resolved_ids = report
                .latest_heads
                .iter()
                .filter_map(|(thread_id, turn_id, _, _)| {
                    turn_id.as_ref().map(|_| thread_id.as_str())
                })
                .collect::<HashSet<_>>();
            if !recovery_thread_ids.is_subset(&resolved_ids) {
                result.complete = false;
                return Some(result);
            }
        }
        for (thread_id, turn_id, status, blocking_failure) in report.latest_heads {
            if !valid_continuation_identifier(&thread_id) {
                return None;
            }
            match (turn_id.as_deref(), status.as_deref()) {
                (None, None) => {}
                (Some(turn_id), Some("completed" | "interrupted" | "failed" | "inProgress"))
                    if valid_continuation_identifier(turn_id) => {}
                _ => return None,
            }
            if blocking_failure
                && (!matches!(status.as_deref(), Some("failed" | "interrupted"))
                    || !recovery_thread_ids.contains(thread_id.as_str()))
            {
                return None;
            }
            result.active |= status.as_deref() == Some("inProgress");
            result.pending_work |= status.as_deref() == Some("inProgress");
            let head = (turn_id, status, blocking_failure);
            if thread_heads
                .get(&thread_id)
                .is_some_and(|prior| prior != &head)
            {
                result.complete = false;
                return Some(result);
            }
            thread_heads.insert(thread_id, head);
        }
    }
    result.observed_threads = thread_heads.len();
    let reported_observed_threads = observed_threads.unwrap_or(0);
    let reported_all_threads_terminal = all_threads_terminal.unwrap_or(0) != 0;
    let reported_terminal_failures = terminal_failures.unwrap_or(0);
    if reported_observed_threads != result.observed_threads
        || (reported_all_threads_terminal && reported_observed_threads == 0)
        || reported_terminal_failures > reported_observed_threads
    {
        result.complete = false;
        return Some(result);
    }
    result.all_threads_terminal = reported_all_threads_terminal;
    result.terminal_failures = reported_terminal_failures;
    result.failed_turns = thread_heads
        .into_iter()
        .filter_map(|(thread_id, (turn_id, status, blocking_failure))| {
            if blocking_failure
                || (status.as_deref() == Some("failed")
                    && !recovery_thread_ids.contains(thread_id.as_str()))
            {
                Some((thread_id, turn_id?))
            } else {
                None
            }
        })
        .collect();
    result.revision = hex::encode(Sha256::digest(
        serde_json::to_vec(&(targets, revisions, &result.verified_desktops)).ok()?,
    ));
    Some(result)
}

const NATIVE_USAGE_LIMIT_COLLECT_METHOD: &str = "collectCodexNativeUsageLimitCandidates";

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NativeUsageLimitPeerHead {
    #[serde(flatten)]
    pub(crate) turn: UnreadyUsageLimitTurn,
    pub(crate) blocks_same_turn: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DisplacedSavedInterruption {
    #[serde(flatten)]
    pub(crate) head: crate::codex_state_db::SavedThreadHead,
    pub(crate) read_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NativeLoadableRecoveryTurn {
    #[serde(flatten)]
    pub(crate) turn: UnreadyUsageLimitTurn,
    /// Latest verification of the original turn receipt.
    pub(crate) verified_at_ms: i64,
}

#[cfg(test)]
impl NativeLoadableRecoveryTurn {
    pub(crate) fn from_turn_for_test(turn: UnreadyUsageLimitTurn) -> Self {
        Self {
            verified_at_ms: turn.read_at_ms,
            turn,
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct NativeUsageLimitSnapshot {
    pub(crate) candidates: Vec<ObservedUsageLimitTurn>,
    pub(crate) main_chat_proxy_turns: Vec<ObservedUsageLimitTurn>,
    pub(crate) unready_turns: Vec<UnreadyUsageLimitTurn>,
    pub(crate) interrupted_turns: Vec<UnreadyUsageLimitTurn>,
    pub(crate) ready_interrupted_turns: Vec<UnreadyUsageLimitTurn>,
    pub(crate) loadable_interrupted_turns: Vec<NativeLoadableRecoveryTurn>,
    pub(crate) loadable_usage_limit_turns: Vec<NativeLoadableRecoveryTurn>,
    pub(crate) unloaded_failure_turns: Vec<UnreadyUsageLimitTurn>,
    pub(crate) conflicting_thread_ids: Vec<String>,
    pub(crate) current_thread_heads: Vec<NativeUsageLimitPeerHead>,
    pub(crate) displaced_saved_interruptions: Vec<DisplacedSavedInterruption>,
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
    include_peer_heads: bool,
    saved_probes_json: &str,
) -> String {
    // Only a coordinated guardian inventory can finish a paged cold sweep.
    let include_cold_heads = scan_id.is_some();
    let scan_id = scan_id.map_or_else(|| "null".to_owned(), |id| format!("\"{id}\""));
    let mut arguments =
        format!("{proxy_turns_json}, {scan_id}, {include_cold_heads}, {include_peer_heads}");
    if include_cold_heads {
        arguments.push_str(", ");
        arguments.push_str(saved_probes_json);
    }
    codex_continuation_bridge_script(NATIVE_USAGE_LIMIT_COLLECT_METHOD, &arguments)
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
    include_peer_heads: bool,
    saved_probes_json: &str,
    authorize: &(impl Fn(bool) -> bool + Sync),
) -> Option<NativeUsageLimitSnapshot> {
    let script = codex_native_usage_limit_collect_script(
        proxy_turns_json,
        scan_id,
        include_peer_heads,
        saved_probes_json,
    );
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
    fn read_receipts<T: serde::de::DeserializeOwned>(
        snapshot: &Value,
        field: &str,
        is_valid: impl FnMut(&T) -> bool,
    ) -> (Vec<T>, bool) {
        match snapshot.get(field) {
            None => (Vec::new(), true),
            Some(Value::Array(rows)) => {
                let turns: Vec<_> = rows
                    .iter()
                    .filter_map(|value| T::deserialize(value).ok())
                    .filter(is_valid)
                    .collect();
                let valid = turns.len() == rows.len();
                (turns, valid)
            }
            Some(_) => (Vec::new(), false),
        }
    }
    let read_turn_receipts =
        |field: &str| read_receipts(snapshot, field, UnreadyUsageLimitTurn::is_valid);
    let read_loadable_receipts = |field: &str| {
        read_receipts(snapshot, field, |receipt: &NativeLoadableRecoveryTurn| {
            receipt.turn.is_valid() && receipt.verified_at_ms >= receipt.turn.read_at_ms
        })
    };
    let (unready_turns, unready_turns_valid) = read_turn_receipts("unreadyTurns");
    let (interrupted_turns, interrupted_turns_valid) = read_turn_receipts("interruptedTurns");
    let (ready_interrupted_turns, ready_interrupted_turns_valid) =
        read_turn_receipts("readyInterruptedTurns");
    let (loadable_interrupted_turns, loadable_interrupted_turns_valid) =
        read_loadable_receipts("loadableInterruptedTurns");
    let (loadable_usage_limit_turns, loadable_usage_limit_turns_valid) =
        read_loadable_receipts("loadableUsageLimitTurns");
    let (unloaded_failure_turns, unloaded_failure_turns_valid) =
        read_turn_receipts("unloadedFailureTurns");
    let (displaced_saved_interruptions, displaced_saved_interruptions_valid) = read_receipts(
        snapshot,
        "displacedSavedInterruptions",
        |receipt: &DisplacedSavedInterruption| receipt.read_at_ms > 0,
    );
    let mut current_thread_heads = Vec::new();
    let peer_heads_valid = match snapshot.get("currentThreadHeads") {
        None => true,
        Some(Value::Array(rows)) => {
            current_thread_heads.extend(
                rows.iter()
                    .filter_map(|row| NativeUsageLimitPeerHead::deserialize(row).ok())
                    .filter(|head| head.turn.is_valid()),
            );
            current_thread_heads.len() == rows.len()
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
        && peer_heads_valid
        && stale_proxy_turns_valid
        && blocked_proxy_turns_valid
        && completed_proxy_turns_valid
        && unlisted_proxy_turns_valid
        && proxy_confirmations_valid
        && unready_turns_valid
        && interrupted_turns_valid
        && ready_interrupted_turns_valid
        && loadable_interrupted_turns_valid
        && loadable_usage_limit_turns_valid
        && unloaded_failure_turns_valid
        && displaced_saved_interruptions_valid;
    Some(NativeUsageLimitSnapshot {
        complete: complete && projection_valid,
        scan_in_progress: !complete
            && projection_valid
            && snapshot.get("scanInProgress").and_then(Value::as_bool) == Some(true),
        candidates,
        main_chat_proxy_turns,
        unready_turns,
        interrupted_turns,
        ready_interrupted_turns,
        loadable_interrupted_turns,
        loadable_usage_limit_turns,
        unloaded_failure_turns,
        conflicting_thread_ids,
        current_thread_heads,
        displaced_saved_interruptions,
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
    LoadableResume {
        expected_turn_id: &'a str,
        usage_limited: bool,
        load_required: bool,
        action_cutoff_ms: i64,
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
    let mut stage = CodexContinuationStage::DesktopDiscovery;
    submit_codex_continuation_with_intent(
        thread_id,
        recovery_id,
        Some(expected_model),
        observed_at_ms,
        CodexContinuationIntent::Aggressive { expected_turn_id },
        CodexContinuationDispatch {
            authorize: &authorize,
            stage: &mut stage,
        },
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
    dispatch: CodexContinuationDispatch<'_>,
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
        dispatch,
    )
    .await
}

pub(crate) async fn submit_codex_loadable_continuation(
    head: &UnreadyUsageLimitTurn,
    recovery_id: &str,
    action_cutoff_ms: i64,
    usage_limited: bool,
    load_required: bool,
    dispatch: CodexContinuationDispatch<'_>,
) -> Result<CodexContinuationResult, String> {
    submit_codex_continuation_with_intent(
        &head.thread_id,
        recovery_id,
        None,
        head.read_at_ms,
        CodexContinuationIntent::LoadableResume {
            expected_turn_id: &head.turn_id,
            usage_limited,
            load_required,
            action_cutoff_ms,
        },
        dispatch,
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
        } | CodexContinuationIntent::LoadableResume { .. }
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
        CodexContinuationIntent::LoadableResume {
            expected_turn_id,
            usage_limited,
            load_required,
            action_cutoff_ms,
        } => {
            if !valid_continuation_identifier(expected_turn_id) {
                return Err("An exact recoverable Codex turn id is required".to_string());
            }
            if action_cutoff_ms <= 0 || action_cutoff_ms > observed_at_ms {
                return Err("The Codex continuation action cutoff is invalid".to_string());
            }
            let turn_id_json =
                serde_json::to_string(expected_turn_id).map_err(|error| error.to_string())?;
            let kind = if usage_limited {
                "usageLimit"
            } else {
                "interrupted"
            };
            codex_continuation_bridge_script(
                "startCodexLoadableContinuation",
                &format!("{thread_id_json}, {recovery_id_json}, {observed_at_ms}, {turn_id_json}, {kind:?}, {load_required}, {action_cutoff_ms}"),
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
    mut dispatch: CodexContinuationDispatch<'_>,
) -> Result<CodexContinuationResult, String> {
    *dispatch.stage = CodexContinuationStage::DesktopDiscovery;
    let (start_script, recovery_id_json) = codex_continuation_start_script(
        thread_id,
        recovery_id,
        expected_model,
        observed_at_ms,
        intent,
    )?;
    let expected_load_turn = match intent {
        CodexContinuationIntent::LoadableResume {
            expected_turn_id, ..
        } => Some(expected_turn_id),
        _ => None,
    };
    let mut diagnostics = Vec::new();
    for (port, targets) in discover_codex_page_targets().await.pages_by_port {
        if let Some(result) = submit_codex_continuation_to_targets_with_load(
            targets,
            port,
            &start_script,
            &recovery_id_json,
            expected_load_turn,
            &mut dispatch,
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
            && value.get("turnId").is_none_or(Value::is_null)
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

#[cfg(test)]
async fn submit_codex_continuation_to_targets(
    targets: Vec<CdpTarget>,
    port: u16,
    start_script: &str,
    recovery_id_json: &str,
    authorize: &(impl Fn(bool) -> bool + Send + Sync),
    diagnostics: &mut Vec<String>,
) -> Result<Option<CodexContinuationResult>, String> {
    let mut stage = CodexContinuationStage::Preparation;
    submit_codex_continuation_to_targets_with_load(
        targets,
        port,
        start_script,
        recovery_id_json,
        None,
        &mut CodexContinuationDispatch {
            authorize,
            stage: &mut stage,
        },
        diagnostics,
    )
    .await
}

async fn submit_codex_continuation_to_targets_with_load(
    targets: Vec<CdpTarget>,
    port: u16,
    start_script: &str,
    recovery_id_json: &str,
    expected_load_turn: Option<&str>,
    dispatch: &mut CodexContinuationDispatch<'_>,
    diagnostics: &mut Vec<String>,
) -> Result<Option<CodexContinuationResult>, String> {
    let authorize = dispatch.authorize;
    let poll_script =
        codex_continuation_bridge_script("readCodexContinuationJob", recovery_id_json);
    let load_script = expected_load_turn
        .map(|_| codex_continuation_bridge_script("loadCodexContinuation", recovery_id_json));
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
        *dispatch.stage = CodexContinuationStage::Preparation;
        let pending_diagnostic = || {
            format!(
                "target {}: continuation is still pending; no second submission was attempted",
                target.id
            )
        };
        let mut load_requested = false;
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
                load_requested |= value.get("loadRequested").and_then(Value::as_bool) == Some(true);
                let intent = value.get("intent").and_then(Value::as_str);
                let submitted = value.get("submitted").and_then(Value::as_bool) == Some(true);
                let attempted =
                    value.get("mutationAttempted").and_then(Value::as_bool) == Some(true);
                let turn_id = value
                    .get("turnId")
                    .and_then(Value::as_str)
                    .filter(|turn_id| !turn_id.trim().is_empty())
                    .map(str::to_owned);
                let has_turn_evidence = value
                    .get("turnId")
                    .is_some_and(|turn_id| !turn_id.is_null());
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
                                    != Some(false)
                                || has_turn_evidence)
                        {
                            return Err(format!("target {}: CDP continuation commit failed: completion acknowledgement is incomplete; result is uncertain", target.id));
                        }
                        let reason = value
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("Codex did not confirm the targeted continuation");
                        let usage_limit_read_unavailable = intent == Some("UsageLimitResume")
                            && value
                                .get("usageLimitReadUnavailable")
                                .and_then(Value::as_bool)
                                == Some(true)
                            && value.get("usageLimitDeferred").and_then(Value::as_bool)
                                == Some(true);
                        let interrupted_renderer_miss = !confirmation_requested
                            && value.get("intent").and_then(Value::as_str)
                                == Some("InterruptedResume")
                            && value
                                .get("interruptedRendererMiss")
                                .and_then(Value::as_bool)
                                == Some(true)
                            && reason == "This Codex renderer does not own the interrupted turn";
                        if !commit_requested
                            && !load_requested
                            && value.get("submitted").and_then(Value::as_bool) == Some(false)
                            && value.get("mutationAttempted").and_then(Value::as_bool)
                                == Some(false)
                            && (usage_limit_read_unavailable
                                || interrupted_renderer_miss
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
                    Some("awaitingLoad") if !load_requested && !confirmation_requested => {
                        *dispatch.stage = CodexContinuationStage::LoadConfirmation;
                        let Some(load_script) = load_script.as_deref().filter(|_| {
                            value.get("baseTurnId").and_then(Value::as_str) == expected_load_turn
                        }) else {
                            break 'preparation "Unexpected Codex continuation load request"
                                .to_string();
                        };
                        // A load is preparation and cannot charge the send
                        // reservation. Recheck it after the CDP socket opens.
                        load_requested = true;
                        let load = tokio::time::timeout_at(
                            preparation_deadline,
                            evaluate_cdp_expression_before_commit(
                                websocket_url,
                                load_script,
                                false,
                                &|_| authorize(false),
                            ),
                        )
                        .await;
                        match load {
                            Ok(Ok(Some(value)))
                                if value
                                    .pointer("/result/result/value/started")
                                    .and_then(Value::as_bool)
                                    == Some(true) => {}
                            Ok(Ok(None)) => {
                                break 'preparation "Continuation authorization was revoked"
                                    .to_string();
                            }
                            _ => {
                                break 'preparation "Codex did not confirm loading the recoverable chat".to_string();
                            }
                        }
                    }
                    Some("prepared") if !confirmation_requested && !commit_requested => {
                        *dispatch.stage = CodexContinuationStage::FinalRead;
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
                        *dispatch.stage = CodexContinuationStage::Authorization;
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
                        *dispatch.stage = CodexContinuationStage::CommitAcknowledgement;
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
                        let acknowledgement = committed
                            .pointer("/result/result/value")
                            .unwrap_or(&Value::Null);
                        let started = acknowledgement.get("started").and_then(Value::as_bool);
                        if started != Some(true) {
                            let no_send_acknowledged = started == Some(false)
                                && acknowledgement
                                    .get("mutationAttempted")
                                    .and_then(Value::as_bool)
                                    == Some(false)
                                && matches!(
                                    acknowledgement.get("submitted"),
                                    None | Some(Value::Bool(false))
                                )
                                && acknowledgement.get("turnId").is_none_or(Value::is_null);
                            if no_send_acknowledged {
                                // A vanished preparation can be retried by a later click.
                                let missing_preparation =
                                    acknowledgement.get("status").and_then(Value::as_str)
                                        == Some("missingPreparation");
                                let is_ribbon_resume = matches!(
                                    intent,
                                    Some("UsageLimitResume" | "InterruptedResume")
                                );
                                return Ok(Some(CodexContinuationResult {
                                    submitted: false,
                                    mutation_attempted: false,
                                    usage_limit_deferred: is_ribbon_resume && missing_preparation,
                                    turn_id: None,
                                    debug_port: Some(port),
                                    target_id: Some(target.id),
                                    message: acknowledgement
                                        .get("reason")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Codex continuation commit was not started")
                                        .to_string(),
                                }));
                            }
                            let has_mutation_evidence = acknowledgement
                                .get("mutationAttempted")
                                .and_then(Value::as_bool)
                                == Some(true)
                                || acknowledgement.get("submitted").and_then(Value::as_bool)
                                    == Some(true)
                                || acknowledgement
                                    .get("turnId")
                                    .is_some_and(|turn_id| !turn_id.is_null());
                            let diagnostic = format!("target {}: CDP continuation commit failed: acknowledgement is incomplete; result is uncertain", target.id);
                            if let Some(result) = reconcile_committed_continuation_job(
                                websocket_url,
                                &poll_script,
                                deadline,
                                port,
                                &target.id,
                            )
                            .await
                            .filter(|result| !has_mutation_evidence || result.mutation_attempted)
                            {
                                return Ok(Some(result));
                            }
                            return Err(diagnostic);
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
        // A load keeps this operation on its renderer. Preserve the actual
        // preparation failure for the recovery blocker's redacted classification.
        let stop_after_load = load_requested.then(|| diagnostic.clone());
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
        if let Some(message) = stop_after_load {
            return Ok(Some(CodexContinuationResult {
                submitted: false,
                mutation_attempted: false,
                usage_limit_deferred: true,
                turn_id: None,
                debug_port: Some(port),
                target_id: Some(target.id),
                message,
            }));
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

fn launch_after_process_check(
    launch_deadline: &Mutex<Option<Instant>>,
    running_process: impl FnOnce() -> Result<Option<PathBuf>, String>,
    already_running: impl FnOnce(&Path) -> String,
    launch: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut deadline = launch_deadline
        .lock()
        .map_err(|_| "Codex Desktop launch state is unavailable.".to_string())?;
    if let Some(running) = running_process()? {
        *deadline = None;
        return Err(already_running(&running));
    }
    // LaunchServices and packaged activation can report success before the
    // shell is visible to the next native process probe.
    if deadline.is_some_and(|expires_at| expires_at > Instant::now()) {
        return Err(
            "A Codex Desktop launch is already pending. Check its connection again.".into(),
        );
    }
    launch()?;
    *deadline = Some(Instant::now() + CODEX_DESKTOP_LAUNCH_VISIBILITY_TIMEOUT);
    Ok(())
}

fn codex_desktop_already_running(running: &Path) -> String {
    format!(
        "Codex Desktop is already running at {}. Check its current connection again.",
        running.display()
    )
}

/// 启动 Codex Desktop，并传入 remote debugging 参数。
pub(crate) fn launch_codex_with_debug_port(
    executable: &Path,
    debug_port: u16,
) -> Result<(), String> {
    launch_after_process_check(
        &CODEX_DESKTOP_LAUNCH_DEADLINE,
        checked_running_codex_desktop,
        codex_desktop_already_running,
        || spawn_codex_with_debug_port(executable, debug_port),
    )
}

fn spawn_codex_with_debug_port(executable: &Path, debug_port: u16) -> Result<(), String> {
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
    launch_after_process_check(
        &CODEX_DESKTOP_LAUNCH_DEADLINE,
        checked_running_codex_desktop,
        |_| "Codex Desktop started again before its routing transition completed".to_string(),
        || spawn_codex_after_takeover(&executable),
    )
}

fn spawn_codex_after_takeover(executable: &Path) -> Result<(), String> {
    let timezone =
        crate::codex_egress_timezone::resolve_launch_timezone(&crate::settings::get_settings());
    let mut command = Command::new(executable);
    apply_codex_launch_timezone(&mut command, timezone.as_deref());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        if let Some(aumid) = windows_launch::resolve_app_id(executable)? {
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
    launch_after_process_check(
        &CODEX_DESKTOP_LAUNCH_DEADLINE,
        checked_running_codex_desktop,
        codex_desktop_already_running,
        || windows_launch::activate(aumid, Some(debug_port)),
    )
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
pub(crate) fn find_platform_codex_executable() -> Option<PathBuf> {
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
    include!("codex_desktop_tests_body.rs");
}
