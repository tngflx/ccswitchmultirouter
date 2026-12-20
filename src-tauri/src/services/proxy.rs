//! 代理服务业务逻辑层
//!
//! 提供代理服务器的启动、停止和配置管理

use crate::app_config::AppType;
use crate::codex_config::{
    legacy_codex_catalog_revisions, LegacyCodexCatalogRevisions, OfficialCatalogRefreshScope,
};
use crate::codex_guardian::{self, GuardianHandle};
use crate::codex_multirouter::projection::{
    ensure_projection_after_official_catalog_refresh, ActivationProjection,
    CodexRoutingProjectionArtifact, CodexRoutingProjectionStatus,
};
use crate::codex_multirouter::schema::CodexRoutingDocument;
use crate::config::{get_claude_settings_path, read_json_file, write_json_file};
use crate::database::{Database, ProviderRevision};
use crate::provider::Provider;
use crate::proxy::providers::codex_route_auth_source;
use crate::proxy::switch_lock::SwitchLockManager;
use crate::proxy::types::*;
use crate::proxy::{external_openai_api, server::ProxyServer};
use crate::services::provider::{
    build_effective_settings_with_common_config, write_live_with_common_config,
    CodexCommonConfigEdit,
};
use semver::Version;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Weak};
use tauri::Emitter;
use tokio::sync::{Mutex, RwLock};
use toml_edit::{DocumentMut, Item};

/// 用于接管 Live 配置时的占位符（避免客户端提示缺少 key，同时不泄露真实 Token）
const PROXY_TOKEN_PLACEHOLDER: &str = "PROXY_MANAGED";
const PORT_OWNERSHIP_GUARD_PREFIX: &str = "PORT_OWNERSHIP_GUARD";
/// Codex 接管时暴露给官方客户端的本地代理入口名称。
const CODEX_LOCAL_PROXY_PROVIDER_NAME: &str = "CCSwitch MultiRouter";
const CODEX_BACKUP_CATALOG_SNAPSHOT: &str = "codexModelCatalogSnapshot";
const TAKEOVER_APPS: [AppType; 4] = [
    AppType::Claude,
    AppType::Codex,
    AppType::Gemini,
    AppType::GrokBuild,
];

fn codex_remote_compaction_capability_for_provider(provider: Option<&Provider>) -> Option<Item> {
    let config = provider?
        .settings_config
        .get("config")?
        .as_str()?
        .parse::<DocumentMut>()
        .ok()?;
    let active_provider_id = config.get("model_provider")?.as_str()?;
    config
        .get("model_providers")?
        .as_table_like()?
        .get(active_provider_id)?
        .as_table_like()?
        .get("capabilities")?
        .as_table_like()?
        .get("remote_compaction")
        .cloned()
}

struct CodexTakeoverCommonEdit<'a> {
    edit: &'a CodexCommonConfigEdit,
    rebuild: &'a dyn Fn(&str) -> Result<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveRestorePolicy {
    RestoreBackup,
    PreserveCurrentUnowned,
    PreserveCurrentUnownedWhenDisabled,
}

pub(crate) fn parse_local_proxy_app(app_type: &str) -> Result<AppType, String> {
    let app = AppType::from_str(app_type).map_err(|e| format!("无效的应用类型: {e}"))?;
    if !app.supports_local_proxy() {
        return Err(format!(
            "应用 {} 不支持 CCSwitchMulti 本地代理",
            app.as_str()
        ));
    }
    Ok(app)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortOwnership {
    CompatibleInstance,
    UnknownOwner,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForcedPortRecoveryTarget {
    VerifiedPreviousInstance,
    CurrentProcess,
    ForeignOwner,
}

fn classify_forced_port_recovery_target(
    current: &crate::process_identity::ProcessIdentity,
    owner: &crate::process_identity::ProcessIdentity,
    verified_previous_ccswitch_listener: bool,
) -> ForcedPortRecoveryTarget {
    if current.matches(owner) {
        ForcedPortRecoveryTarget::CurrentProcess
    } else if current.same_executable(owner) || verified_previous_ccswitch_listener {
        ForcedPortRecoveryTarget::VerifiedPreviousInstance
    } else {
        ForcedPortRecoveryTarget::ForeignOwner
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForcedPortRecoveryResult {
    pub app_type: String,
    pub port: u16,
    pub released_pid: Option<u32>,
    pub takeover_restored: bool,
}

fn proxy_identity_matches_verified_process(
    payload: &Value,
    port: u16,
    listener_pid: u32,
    process: &crate::process_identity::ProcessIdentity,
    expected_config_scope: &str,
) -> bool {
    let process_executable_identity =
        crate::process_identity::executable_fingerprint(&process.executable_path);
    let app_matches = payload
        .get("app")
        .and_then(Value::as_str)
        .is_some_and(|app| app.trim().eq_ignore_ascii_case("ccswitchmulti"));
    let version_matches = payload
        .get("version")
        .and_then(Value::as_str)
        .and_then(|version| Version::parse(version.trim()).ok())
        .zip(Version::parse(env!("CARGO_PKG_VERSION")).ok())
        .is_some_and(|(remote, local)| remote.major == local.major);
    let claimed_pid = payload
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    let claimed_start = payload
        .get("process_started_at_ticks")
        .and_then(Value::as_u64);
    let claimed_executable = payload.get("executable_identity").and_then(Value::as_str);
    let listener_matches = payload.get("port").and_then(Value::as_u64) == Some(u64::from(port))
        && payload.get("running").and_then(Value::as_bool) == Some(true);
    let instance_present = payload
        .get("instance_id")
        .and_then(Value::as_str)
        .is_some_and(|instance| !instance.trim().is_empty());
    let config_scope_matches =
        payload.get("config_scope").and_then(Value::as_str) == Some(expected_config_scope);
    let runtime_matches = payload.get("runtime_api_version").and_then(Value::as_u64)
        == Some(u64::from(PROXY_RUNTIME_API_VERSION));
    let role_matches = payload.get("listener_role").and_then(Value::as_str) == Some("takeover");

    app_matches
        && version_matches
        && claimed_pid == Some(listener_pid)
        && listener_pid == process.pid
        && claimed_start == Some(process.started_at_ticks)
        && crate::process_identity::executable_matches_current(&process.executable_path)
        && claimed_executable == Some(process_executable_identity.as_str())
        && listener_matches
        && instance_present
        && config_scope_matches
        && runtime_matches
        && role_matches
}

fn proxy_status_matches_previous_ccswitch_instance(
    payload: &Value,
    port: u16,
    owner: &crate::process_identity::ProcessIdentity,
    expected_config_scope: &str,
) -> bool {
    let app_matches = payload
        .get("app")
        .and_then(Value::as_str)
        .is_some_and(|app| app.trim().eq_ignore_ascii_case("ccswitchmulti"));
    let version_matches = payload
        .get("version")
        .and_then(Value::as_str)
        .and_then(|version| Version::parse(version.trim()).ok())
        .zip(Version::parse(env!("CARGO_PKG_VERSION")).ok())
        .is_some_and(|(remote, local)| remote.major == local.major);
    let claimed_pid = payload
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    let claimed_start = payload
        .get("process_started_at_ticks")
        .and_then(Value::as_u64);
    let claimed_executable = payload.get("executable_identity").and_then(Value::as_str);
    let owner_executable = crate::process_identity::executable_fingerprint(&owner.executable_path);
    let listener_matches = payload.get("port").and_then(Value::as_u64) == Some(u64::from(port))
        && payload.get("running").and_then(Value::as_bool) == Some(true);
    let instance_present = payload
        .get("instance_id")
        .and_then(Value::as_str)
        .is_some_and(|instance| !instance.trim().is_empty());
    let config_scope_matches =
        payload.get("config_scope").and_then(Value::as_str) == Some(expected_config_scope);
    let runtime_present = payload
        .get("runtime_api_version")
        .and_then(Value::as_u64)
        .is_some_and(|version| version > 0);
    let role_matches = payload.get("listener_role").and_then(Value::as_str) == Some("takeover");

    app_matches
        && version_matches
        && claimed_pid == Some(owner.pid)
        && claimed_start == Some(owner.started_at_ticks)
        && claimed_executable == Some(owner_executable.as_str())
        && listener_matches
        && instance_present
        && config_scope_matches
        && runtime_present
        && role_matches
}

async fn read_proxy_status_payload(port: u16) -> Option<Value> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_millis(500))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{port}/status"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

pub(crate) async fn probe_proxy_port(port: u16) -> PortOwnership {
    if port == 0 {
        return PortOwnership::Unreachable;
    }
    let Some(owner_before) = crate::process_identity::tcp_listener_owner_pid(port) else {
        return PortOwnership::Unreachable;
    };
    let Some(process_before) = crate::process_identity::process_identity(owner_before) else {
        return PortOwnership::UnknownOwner;
    };

    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_millis(500))
        .build()
    {
        Ok(client) => client,
        Err(_) => return PortOwnership::UnknownOwner,
    };
    let response = match client
        .get(format!("http://127.0.0.1:{port}/status"))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(_) => return PortOwnership::UnknownOwner,
        Err(_) => return PortOwnership::UnknownOwner,
    };
    let payload = match response.json::<Value>().await {
        Ok(payload) => payload,
        Err(_) => return PortOwnership::UnknownOwner,
    };

    let Some(owner_after) = crate::process_identity::tcp_listener_owner_pid(port) else {
        return PortOwnership::UnknownOwner;
    };
    let Some(process_after) = crate::process_identity::process_identity(owner_after) else {
        return PortOwnership::UnknownOwner;
    };
    if owner_before != owner_after || !process_before.matches(&process_after) {
        return PortOwnership::UnknownOwner;
    }

    let expected_config_scope = crate::process_identity::config_scope_fingerprint();
    if proxy_identity_matches_verified_process(
        &payload,
        port,
        owner_after,
        &process_after,
        &expected_config_scope,
    ) {
        PortOwnership::CompatibleInstance
    } else {
        PortOwnership::UnknownOwner
    }
}

fn should_run_codex_post_takeover(app_type: &AppType) -> bool {
    matches!(app_type, AppType::Codex)
}

fn run_automatic_codex_desktop_effect(effect: impl FnOnce()) {
    if crate::config::automatic_codex_desktop_effects_allowed() {
        effect();
    }
}

/// Select one already-enabled local-proxy app to restore the shared listener.
///
/// All local-proxy apps share one listener, so recovering it once is sufficient.
/// Codex is preferred because it is the only client whose startup is gated on the
/// local routing readiness result; the remaining order is deterministic for logs
/// and manual recovery receipts.
fn configured_listener_recovery_app(status: &ProxyTakeoverStatus) -> Option<AppType> {
    if status.codex {
        Some(AppType::Codex)
    } else if status.claude {
        Some(AppType::Claude)
    } else if status.gemini {
        Some(AppType::Gemini)
    } else if status.grokbuild {
        Some(AppType::GrokBuild)
    } else {
        None
    }
}

/// 代理接管模式下需要从 Claude Live 配置中移除的"模型覆盖"字段。
///
/// 原因：接管模式下 `*_MODEL` 必须由 CC Switch 写成稳定的 Claude 角色别名，
/// 再由本地代理映射到当前供应商真实模型；`*_MODEL_NAME` 也需要同步接管，
/// 否则 Claude Code 模型菜单会残留上一个供应商的显示名称。
const CLAUDE_MODEL_OVERRIDE_ENV_KEYS: [&str; 12] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_REASONING_MODEL", // legacy: 已废弃，但旧配置可能残留
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_SMALL_FAST_MODEL", // Legacy key (已废弃)：历史版本使用该字段区分 small/fast 模型
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

const CLAUDE_TAKEOVER_HAIKU_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_TAKEOVER_SONNET_MODEL: &str = "claude-sonnet-5";
const CLAUDE_TAKEOVER_OPUS_MODEL: &str = "claude-opus-5";
const CLAUDE_TAKEOVER_FABLE_MODEL: &str = "claude-fable-5";
// 写给 Claude Code 时沿用文档示例的大写形式；解析侧大小写不敏感。
const CLAUDE_ONE_M_MARKER_FOR_CLIENT: &str = "[1M]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeTakeoverAuthPolicy {
    PreserveExistingOrAuthToken,
    ManagedAccount { keep_auth_token: bool },
}

#[derive(Default)]
struct CodexGuardianLifecycle {
    handle: Option<GuardianHandle>,
    retain_observation: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexDesktopRepair {
    ConnectExisting,
    LaunchIfClosed,
}

#[derive(Clone)]
pub struct ProxyService {
    db: Arc<Database>,
    server: Arc<RwLock<Option<ProxyServer>>>,
    external_openai_api_server: Arc<RwLock<Option<ProxyServer>>>,
    /// AppHandle，用于传递给 ProxyServer 以支持故障转移时的 UI 更新
    app_handle: Arc<RwLock<Option<tauri::AppHandle>>>,
    switch_locks: SwitchLockManager,
    // Enabling takeover needs a listener before it can commit the enabled flag.
    // Keep automatic shutdown out of that interval across all supported apps.
    // When both locks are needed, take the app switch lock first.
    takeover_transition: Arc<RwLock<()>>,
    codex_guardian: Arc<Mutex<CodexGuardianLifecycle>>,
    pub(crate) codex_guardian_status: Arc<Mutex<codex_guardian::CodexGuardianStatus>>,
    /// 启动恢复失败但端口只是被临时占用时保留的接管意图。
    ///
    /// 覆盖安装/强杀会在监听端口上留下一个当前用户无法核验的占用者；旧实现
    /// 直接清除 takeover 状态，于是占用者消失后也没有任何重试，用户只能手动
    /// 重新启用。这里保留一个有期限的待恢复意图，交给 5 秒监听守护重试。
    pending_takeover_restore: Arc<Mutex<Option<PendingTakeoverRestore>>>,
}

#[derive(Debug, Default)]
pub(crate) struct OfficialCatalogPublication {
    pub(crate) snapshot_changed: bool,
    completed: std::sync::Mutex<Option<LegacyCatalogPublicationStamp>>,
}

impl OfficialCatalogPublication {
    pub(crate) fn new(snapshot_changed: bool) -> Self {
        Self {
            snapshot_changed,
            completed: std::sync::Mutex::new(None),
        }
    }
}

#[derive(Debug)]
struct LegacyCatalogPublicationStamp {
    db: Weak<Database>,
    provider_id: String,
    provider_revision: ProviderRevision,
    revisions: LegacyCodexCatalogRevisions,
}

impl LegacyCatalogPublicationStamp {
    fn matches_current(
        &self,
        db: &Arc<Database>,
        provider_id: &str,
        provider_revision: ProviderRevision,
        read_revisions: impl FnOnce() -> Option<LegacyCodexCatalogRevisions>,
    ) -> bool {
        Weak::ptr_eq(&self.db, &Arc::downgrade(db))
            && self.provider_id == provider_id
            && self.provider_revision == provider_revision
            && read_revisions().as_ref() == Some(&self.revisions)
            // An external SQLite writer is independent of the publication lock.
            && db.provider_revision().ok() == Some(provider_revision)
    }
}

/// 有期限的「端口释放后自动恢复接管」意图。
#[derive(Debug, Clone)]
pub(crate) struct PendingTakeoverRestore {
    pub app_type: String,
    pub deadline: std::time::Instant,
    pub attempts: u32,
    pub last_error: Option<String>,
}

/// 自动重试窗口。覆盖安装后残留占用通常在一两分钟内消失；超时后交回用户。
pub(crate) const PENDING_TAKEOVER_RESTORE_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

/// 端口占用守卫的前缀，用于把「端口被占用」与其它恢复失败区分开。
pub(crate) fn is_port_ownership_guard_error(error: &str) -> bool {
    error.trim_start().starts_with(PORT_OWNERSHIP_GUARD_PREFIX)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HotSwitchOutcome {
    pub logical_target_changed: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum AutomaticSwitchReason {
    Failover,
    Recovery,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAuthFacadeReprojectionOutcome {
    pub applied: bool,
    pub facade_changed: bool,
    pub codex_restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facade: Option<String>,
}

impl ProxyService {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            server: Arc::new(RwLock::new(None)),
            external_openai_api_server: Arc::new(RwLock::new(None)),
            app_handle: Arc::new(RwLock::new(None)),
            switch_locks: SwitchLockManager::new(),
            takeover_transition: Arc::new(RwLock::new(())),
            codex_guardian: Arc::new(Mutex::new(CodexGuardianLifecycle::default())),
            codex_guardian_status: Arc::new(Mutex::new(codex_guardian::CodexGuardianStatus {
                active: false,
                codex_running: false,
                cdp_available: false,
                desktop_connection_state: codex_guardian::CodexDesktopConnectionState::Unconfirmed,
                injected_target_count: 0,
                injected: false,
                picker_ready_target_count: 0,
                picker_status: crate::codex_desktop::CodexModelPickerReadiness::Unverified,
                picker_diagnostics: None,
                composer_effort_options: None,
                picker_verification_issues: Vec::new(),
                last_event: String::new(),
                message: String::new(),
            })),
            pending_takeover_restore: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    fn apply_claude_takeover_fields(config: &mut Value, proxy_url: &str) {
        Self::apply_claude_takeover_fields_with_policy(
            config,
            proxy_url,
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken,
        );
    }

    fn apply_claude_takeover_fields_for_provider(
        config: &mut Value,
        proxy_url: &str,
        provider: &Provider,
    ) {
        let auth_policy = if provider.uses_managed_account_auth() {
            // Codex 系（含仅凭 base_url 识别、无 provider_type meta 的）必须保留
            // ANTHROPIC_AUTH_TOKEN 占位符：Claude Code 缺该键会弹登录提示（#3784）。
            // Copilot 默认同样注入 AUTH_TOKEN 占位符：Claude Code（实测 2.1.220）
            // 对 ANTHROPIC_API_KEY 会弹"是否使用该自定义 key"确认框且默认
            // "No (recommended)"，按默认走后占位符被忽略、落入 Not logged in
            // （并非 sk-ant-* 格式校验——headless 下占位符原样出站）；AUTH_TOKEN
            // 作为网关 Bearer 被直接信任，零弹窗。仅当供应商表单显式选择了
            // ANTHROPIC_API_KEY（meta.apiKeyField）时才保留 API_KEY 占位，以规避
            // 与 /login 管理的 key 冲突（#1049）。
            ClaudeTakeoverAuthPolicy::ManagedAccount {
                keep_auth_token: !provider.is_github_copilot()
                    || !provider.claude_uses_api_key_field(),
            }
        } else {
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken
        };
        // Copilot/Codex 接管时 live config 可能还是旧供应商；显示模型必须跟随目标 provider。
        let takeover_model_fields = if provider.uses_managed_account_auth() {
            Self::build_claude_takeover_model_fields(&provider.settings_config)
        } else {
            Self::build_claude_takeover_model_fields(config)
        };

        Self::apply_claude_takeover_fields_with_policy_and_models(
            config,
            proxy_url,
            auth_policy,
            takeover_model_fields,
        );
    }

    fn apply_codex_takeover_fields_for_provider(
        settings: &mut Value,
        proxy_base_url: &str,
        provider: &Provider,
        providers_by_id: Option<&HashMap<String, Provider>>,
        respect_system_proxy: bool,
    ) -> Result<(), String> {
        if !crate::proxy::providers::is_codex_official_provider(provider) {
            if let Some(auth) = settings.get_mut("auth").and_then(Value::as_object_mut) {
                auth.insert("OPENAI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
            } else if let Some(root) = settings.as_object_mut() {
                root.insert(
                    "auth".to_string(),
                    json!({ "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER }),
                );
            }
        }

        let config_text = settings
            .get("config")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let projected = Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
            &config_text,
            proxy_base_url,
            Some(provider),
            providers_by_id,
            None,
            respect_system_proxy,
        )?;
        settings["config"] = json!(projected);
        Self::sync_codex_model_catalog_projection_flag(settings, Some(provider));
        Ok(())
    }

    fn apply_claude_takeover_fields_with_policy(
        config: &mut Value,
        proxy_url: &str,
        auth_policy: ClaudeTakeoverAuthPolicy,
    ) {
        // 必须在 remove/insert 前 snapshot：避免读到自己刚写入的接管别名。
        let takeover_model_fields = Self::build_claude_takeover_model_fields(config);

        Self::apply_claude_takeover_fields_with_policy_and_models(
            config,
            proxy_url,
            auth_policy,
            takeover_model_fields,
        );
    }

    fn apply_claude_takeover_fields_with_policy_and_models(
        config: &mut Value,
        proxy_url: &str,
        auth_policy: ClaudeTakeoverAuthPolicy,
        takeover_model_fields: Vec<(&'static str, String)>,
    ) {
        if !config.is_object() {
            *config = json!({});
        }

        let root = config
            .as_object_mut()
            .expect("Claude config should be normalized to an object");
        let env = root.entry("env".to_string()).or_insert_with(|| json!({}));
        if !env.is_object() {
            *env = json!({});
        }

        let env = env
            .as_object_mut()
            .expect("Claude env should be normalized to an object");
        env.insert("ANTHROPIC_BASE_URL".to_string(), json!(proxy_url));

        for key in CLAUDE_MODEL_OVERRIDE_ENV_KEYS {
            env.remove(key);
        }

        for (key, value) in takeover_model_fields {
            env.insert(key.to_string(), Value::String(value));
        }

        let token_keys = [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ];

        match auth_policy {
            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken => {
                let mut replaced_any = false;
                for key in token_keys {
                    if env.contains_key(key) {
                        env.insert(key.to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
                        replaced_any = true;
                    }
                }

                if !replaced_any {
                    env.insert(
                        "ANTHROPIC_AUTH_TOKEN".to_string(),
                        json!(PROXY_TOKEN_PLACEHOLDER),
                    );
                }
            }
            ClaudeTakeoverAuthPolicy::ManagedAccount { keep_auth_token } => {
                for key in token_keys {
                    env.remove(key);
                }
                // 只注入一个认证键：两者同时存在会触发 Claude Code 的
                // "Both ANTHROPIC_AUTH_TOKEN and ANTHROPIC_API_KEY set" 警告（#4919）。
                // - Codex 系保留 AUTH_TOKEN：缺该键 Claude Code 会弹登录提示（#3784）。
                //   无条件注入而非"已存在才保留"：热切换路径传入的是 provider
                //   settings（预设不含该键），且旧版接管已把存量用户 live 中的键删光。
                // - Copilot 默认 AUTH_TOKEN：API_KEY 占位符会触发 Claude Code 的
                //   自定义 key 确认框（默认 "No (recommended)"），按默认走即
                //   Not logged in；仅当表单显式选择了 ANTHROPIC_API_KEY 时才用
                //   API_KEY 占位以规避 /login key 冲突（#1049）。
                if keep_auth_token {
                    env.insert(
                        "ANTHROPIC_AUTH_TOKEN".to_string(),
                        json!(PROXY_TOKEN_PLACEHOLDER),
                    );
                } else {
                    env.insert(
                        "ANTHROPIC_API_KEY".to_string(),
                        json!(PROXY_TOKEN_PLACEHOLDER),
                    );
                }
            }
        }
    }

    fn build_claude_takeover_model_fields(config: &Value) -> Vec<(&'static str, String)> {
        let Some(env) = config.get("env").and_then(Value::as_object) else {
            return Vec::new();
        };

        let default_model = Self::claude_env_string(env, "ANTHROPIC_MODEL");
        let small_fast_model = Self::claude_env_string(env, "ANTHROPIC_SMALL_FAST_MODEL");
        let haiku_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .or(small_fast_model)
            .or(default_model);
        let sonnet_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_SONNET_MODEL")
            .or(default_model)
            .or(small_fast_model);
        let opus_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_OPUS_MODEL")
            .or(default_model)
            .or(small_fast_model);
        // Fable 未配置时不写稳定别名；映射侧会 fable→opus 降级（与官方一致）。
        let fable_model = Self::claude_env_string(env, "ANTHROPIC_DEFAULT_FABLE_MODEL");

        let subagent_model = Self::claude_env_string(env, "CLAUDE_CODE_SUBAGENT_MODEL");

        let mut fields = Vec::with_capacity(9);
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            CLAUDE_TAKEOVER_HAIKU_MODEL,
            false,
            haiku_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            CLAUDE_TAKEOVER_SONNET_MODEL,
            true,
            sonnet_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            CLAUDE_TAKEOVER_OPUS_MODEL,
            true,
            opus_model,
        );
        Self::push_claude_takeover_role_fields(
            &mut fields,
            env,
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
            CLAUDE_TAKEOVER_FABLE_MODEL,
            true,
            fable_model,
        );
        if let Some(subagent_model) = subagent_model {
            fields.push(("CLAUDE_CODE_SUBAGENT_MODEL", subagent_model.to_string()));
        }
        fields
    }

    fn push_claude_takeover_role_fields(
        fields: &mut Vec<(&'static str, String)>,
        env: &Map<String, Value>,
        model_key: &'static str,
        name_key: &'static str,
        takeover_model: &'static str,
        supports_one_m: bool,
        upstream_model: Option<&str>,
    ) {
        let Some(upstream_model) = upstream_model else {
            return;
        };

        let mut client_model = takeover_model.to_string();
        if supports_one_m && Self::has_claude_one_m_marker(upstream_model) {
            client_model.push_str(CLAUDE_ONE_M_MARKER_FOR_CLIENT);
        }
        fields.push((model_key, client_model));

        let display_name = Self::claude_env_string(env, name_key)
            .map(str::to_string)
            .unwrap_or_else(|| Self::strip_claude_one_m_marker(upstream_model));
        if !display_name.is_empty() {
            fields.push((name_key, display_name));
        }
    }

    fn claude_env_string<'a>(env: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        env.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn has_claude_one_m_marker(model: &str) -> bool {
        model
            .trim_end()
            .to_ascii_lowercase()
            .ends_with(crate::claude_desktop_config::ONE_M_CONTEXT_MARKER)
    }

    fn strip_claude_one_m_marker(model: &str) -> String {
        crate::proxy::model_mapper::strip_one_m_suffix_for_upstream(model)
            .trim()
            .to_string()
    }

    fn claude_provider_with_effective_settings(
        &self,
        provider: &Provider,
    ) -> Result<Provider, String> {
        let mut effective_provider = provider.clone();
        effective_provider.settings_config = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::Claude,
            provider,
        )
        .map_err(|e| format!("构建 claude 有效配置失败: {e}"))?;
        Ok(effective_provider)
    }

    pub async fn sync_claude_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        let effective_provider = self.claude_provider_with_effective_settings(provider)?;
        let mut effective_settings = effective_provider.settings_config.clone();
        let (proxy_url, _) = self.build_proxy_urls().await?;

        Self::apply_claude_takeover_fields_for_provider(
            &mut effective_settings,
            &proxy_url,
            &effective_provider,
        );
        self.write_claude_live(&effective_settings)?;
        Ok(())
    }

    pub async fn sync_codex_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        self.sync_codex_live_from_provider_while_proxy_active_with_edit(provider, None)
            .await
    }

    pub(crate) async fn sync_codex_live_from_provider_while_proxy_active_with_edit(
        &self,
        provider: &Provider,
        edit: Option<&CodexCommonConfigEdit>,
    ) -> Result<(), String> {
        self.sync_codex_live_from_provider_while_proxy_active_inner(provider, false, edit)
            .await
            .map(|_| ())
    }

    pub(crate) fn apply_codex_common_edit_to_live_while_proxy_inactive(
        &self,
        edit: &CodexCommonConfigEdit,
    ) -> Result<(), String> {
        // The recovery backup has been updated, but publishing a provider
        // snapshot here would also change takeover routing and catalog state.
        // Apply only the preference delta so restore's live-wins merge sees it.
        crate::codex_config::reconcile_codex_live_config_if(|live| {
            let edited = edit.apply_without_mcp(live)?;
            Ok((edited != live).then_some(edited))
        })
        .map(|_| ())
        .map_err(|e| format!("写入 Codex 用户偏好失败: {e}"))
    }

    async fn sync_codex_live_from_provider_while_proxy_active_inner(
        &self,
        provider: &Provider,
        capture_activation: bool,
        edit: Option<&CodexCommonConfigEdit>,
    ) -> Result<Option<ActivationProjection>, String> {
        let existing_live = if edit.is_some() {
            Some(self.read_codex_live()?)
        } else {
            self.read_codex_live().ok()
        };
        let mut effective_settings = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::Codex,
            provider,
        )
        .map_err(|e| format!("构建 codex 有效配置失败: {e}"))?;
        let (_, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let providers_by_id = self.codex_providers_by_id()?;
        let respect_system_proxy = self.codex_respect_system_proxy_enabled();
        let provider_config = edit
            .and_then(|_| effective_settings.get("config").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        let rebuild = |live: &str| {
            let merged =
                Self::merge_codex_provider_config_for_takeover(live, &provider_config, provider)?;
            Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
                &merged,
                &proxy_codex_base_url,
                Some(provider),
                Some(&providers_by_id),
                None,
                respect_system_proxy,
            )
        };
        let common_edit = edit.map(|edit| CodexTakeoverCommonEdit {
            edit,
            rebuild: &rebuild,
        });
        if let Some(existing_live) = existing_live.as_ref().filter(|_| common_edit.is_none()) {
            Self::preserve_codex_user_config_from_existing_config(
                &mut effective_settings,
                existing_live,
                provider,
            )?;
        }
        // Keep the provider-derived TOML free of preferences from the initial
        // live snapshot. Both the native and placeholder write paths use the
        // current live TOML once they enter reconciliation.
        Self::apply_codex_takeover_fields_for_provider(
            &mut effective_settings,
            &proxy_codex_base_url,
            provider,
            Some(&providers_by_id),
            respect_system_proxy,
        )?;

        self.write_codex_takeover_live_for_activation(
            &effective_settings,
            provider,
            capture_activation,
            common_edit.as_ref(),
        )
    }

    pub async fn sync_grok_live_from_provider_while_proxy_active(
        &self,
        provider: &Provider,
    ) -> Result<(), String> {
        let existing_live = self.read_grok_live().ok();
        let mut effective_settings = build_effective_settings_with_common_config(
            self.db.as_ref(),
            &AppType::GrokBuild,
            provider,
        )
        .map_err(|e| format!("构建 Grok Build 有效配置失败: {e}"))?;
        if let Some(existing_live) = existing_live.as_ref() {
            Self::preserve_toml_mcp_servers_from_existing_config(
                &mut effective_settings,
                existing_live,
            )?;
        }
        let (proxy_url, _) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));
        Self::apply_grok_takeover_fields(&mut effective_settings, &proxy_grok_base_url)?;
        self.write_grok_live(&effective_settings)
    }

    fn get_current_provider_for_app(&self, app_type: &AppType) -> Result<Option<Provider>, String> {
        let Some(current_id) = crate::settings::get_effective_current_provider(&self.db, app_type)
            .map_err(|e| format!("获取 {app_type:?} 当前供应商失败: {e}"))?
        else {
            return Ok(None);
        };

        self.db
            .get_provider_by_id(&current_id, app_type.as_str())
            .map_err(|e| format!("读取 {app_type:?} 当前供应商失败: {e}"))
    }

    async fn refresh_active_target_from_current_provider(&self, app_type: &AppType) {
        let Ok(Some(provider)) = self.get_current_provider_for_app(app_type) else {
            return;
        };
        if let Some(server) = self.server.read().await.as_ref() {
            server
                .set_active_target(app_type.as_str(), &provider.id, &provider.name)
                .await;
        }
    }

    async fn rollback_hot_switch_preparation(
        &self,
        app_type: &AppType,
        previous_backup: Option<&LiveBackup>,
        previous_provider_id: Option<&str>,
        should_sync_backup: bool,
        live_taken_over: bool,
        previous_live_before_direct_write: Option<&Value>,
    ) {
        if !should_sync_backup {
            return;
        }

        let rollback_result = match previous_backup {
            Some(backup) => {
                self.db
                    .save_live_backup(app_type.as_str(), &backup.original_config)
                    .await
            }
            None => self.db.delete_live_backup(app_type.as_str()).await,
        };
        if let Err(error) = rollback_result {
            log::error!("{} 热切换失败后恢复原备份失败: {error}", app_type.as_str());
        }

        if let Some(previous_live) = previous_live_before_direct_write {
            if let Err(error) = self.write_codex_live_snapshot(previous_live, false) {
                log::error!(
                    "{} 热切换失败后恢复直接写入前的 Live 配置失败: {error}",
                    app_type.as_str()
                );
            }
            return;
        }

        let Some(previous_provider_id) = previous_provider_id else {
            return;
        };
        let Ok(Some(previous_provider)) = self
            .db
            .get_provider_by_id(previous_provider_id, app_type.as_str())
        else {
            return;
        };

        let live_result = if matches!(app_type, AppType::Claude) {
            self.sync_claude_live_from_provider_while_proxy_active(&previous_provider)
                .await
        } else if live_taken_over && matches!(app_type, AppType::Codex) {
            self.sync_codex_live_from_provider_while_proxy_active(&previous_provider)
                .await
        } else if live_taken_over && matches!(app_type, AppType::GrokBuild) {
            self.sync_grok_live_from_provider_while_proxy_active(&previous_provider)
                .await
        } else {
            Ok(())
        };
        if let Err(error) = live_result {
            log::error!(
                "{} 热切换失败后恢复原 Live 配置失败: {error}",
                app_type.as_str()
            );
        }
    }

    fn require_current_provider_for_app(&self, app_type: &AppType) -> Result<Provider, String> {
        self.get_current_provider_for_app(app_type)?
            .ok_or_else(|| format!("{app_type:?} 当前供应商不存在，无法接管 Live 配置"))
    }

    /// 设置 AppHandle（在应用初始化时调用）
    pub fn set_app_handle(&self, handle: tauri::AppHandle) {
        crate::services::codex_oauth_models::register_public_catalog_app_handle(handle.clone());
        futures::executor::block_on(async {
            *self.app_handle.write().await = Some(handle);
        });
    }

    pub(crate) async fn reconcile_official_codex_catalog_projection(
        &self,
        router_provider_id: Option<&str>,
        publication: Option<&OfficialCatalogPublication>,
    ) -> Result<Option<CodexRoutingProjectionStatus>, &'static str> {
        let _guard = self.lock_switch_for_app(AppType::Codex.as_str()).await;
        let takeover_enabled = self
            .db
            .get_proxy_config_for_app(AppType::Codex.as_str())
            .await
            .map(|config| config.enabled)
            .map_err(|_| "takeover_status_unavailable");
        let reconcile = || {
            self.reconcile_locked_official_codex_catalog_projection(
                router_provider_id,
                publication,
                takeover_enabled,
            )
        };
        match reconcile() {
            Err("active_provider_changed") => reconcile(),
            result => result,
        }
    }

    fn reconcile_locked_official_codex_catalog_projection(
        &self,
        router_provider_id: Option<&str>,
        publication: Option<&OfficialCatalogPublication>,
        takeover_enabled: Result<bool, &'static str>,
    ) -> Result<Option<CodexRoutingProjectionStatus>, &'static str> {
        // Resolve the provider and its revision after waiting for the public
        // snapshot commit. Keep the lock through legacy reuse or publication.
        let publish_guard = crate::codex_multirouter::projection::lock_projection_publication();
        // An explicit workspace repair has the same active V2 scope as the
        // projection retry command. Legacy and background refreshes may only
        // update a catalog that an active takeover already owns.
        if router_provider_id.is_none() {
            Self::verify_current_official_catalog_takeover_ownership(takeover_enabled)?;
        }
        let provider_revision = self.db.provider_revision();
        let provider_id = crate::codex_multirouter::active_codex_router_id(&self.db)
            .map_err(|_| "active_provider_unavailable")?
            .ok_or("no_active_codex_provider")?;
        let explicitly_requested = router_provider_id == Some(provider_id.as_str());
        if router_provider_id.is_some()
            && !explicitly_requested
            && !publication.is_some_and(|publication| publication.snapshot_changed)
        {
            return Err("requested_router_not_active");
        }
        let provider = self
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .map_err(|_| "active_provider_unavailable")?
            .ok_or("no_active_codex_provider")?;

        let routing = provider
            .settings_config
            .get("codexRouting")
            .and_then(|routing| CodexRoutingDocument::parse(routing).ok());

        match routing {
            Some(CodexRoutingDocument::V2(_)) => {
                // The shared V2 publisher takes this lock around compilation
                // and live verification.
                drop(publish_guard);
                let scope = if explicitly_requested {
                    OfficialCatalogRefreshScope::ActiveRouter
                } else {
                    OfficialCatalogRefreshScope::Takeover
                };
                if router_provider_id.is_some() {
                    // A changed shared snapshot also affects the Router that
                    // took ownership during the fetch. It must already own the
                    // live catalog if it differs from the requested Router.
                    Self::verify_current_official_catalog_live_ownership(scope)?;
                }
                // The same fetch may wake both a workspace caller and the automatic
                // publisher. Only the first successful publish should rewrite the
                // outputs. Read-back compares them to the current public snapshot.
                let status =
                    ensure_projection_after_official_catalog_refresh(&self.db, &provider.id, scope)
                        .map_err(|error| match error {
                            crate::error::AppError::Conflict(_) => "active_provider_changed",
                            _ => "projection_outputs_unconfirmed",
                        })?;
                if status.last_error_code.is_some() {
                    Self::verify_current_official_catalog_live_ownership(scope)?;
                }
                return Ok(Some(status));
            }
            None if explicitly_requested => return Err("provider_not_cc_switch_router"),
            _ => {}
        }

        if router_provider_id.is_some() {
            Self::verify_current_official_catalog_takeover_ownership(takeover_enabled)?;
        }
        let provider_revision = provider_revision.map_err(|_| "active_provider_unavailable")?;
        // Two callers can share an upstream fetch without sharing their
        // authorization. Once ownership is confirmed, avoid republishing the
        // same legacy outputs unless the database or live files changed.
        let mut completed = publication.and_then(|publication| publication.completed.lock().ok());
        if completed
            .as_deref()
            .and_then(Option::as_ref)
            .is_some_and(|stamp| {
                stamp.matches_current(
                    &self.db,
                    &provider_id,
                    provider_revision,
                    legacy_codex_catalog_revisions,
                )
            })
        {
            return Ok(None);
        }
        let verify_provider_revision = || {
            if self.db.provider_revision().ok() != Some(provider_revision) {
                return Err(crate::error::AppError::Conflict(
                    "Codex providers changed during official catalog refresh".to_string(),
                ));
            }
            Ok(())
        };
        verify_provider_revision().map_err(|_| "active_provider_changed")?;
        let settings = Self::codex_settings_for_model_catalog_projection(
            &provider.settings_config,
            Some(&provider),
        );
        let profile = crate::proxy::providers::resolve_codex_catalog_tool_profile(&provider);
        let provider_context = crate::codex_config::codex_provider_classification_context(&self.db)
            .map_err(|_| "projection_outputs_unconfirmed")?;
        // Apply just the catalog projection to the current takeover config. The
        // config-only reconciler preserves the login and retries a concurrent edit.
        crate::codex_config::reconcile_codex_live_catalog_atomic(
            &settings,
            profile,
            &provider_context,
            crate::codex_config::CodexCatalogOwner {
                logical_provider: Some(&provider.id),
                is_official: crate::codex_config::codex_provider_record_is_official(&provider),
            },
            |live_config| {
                OfficialCatalogRefreshScope::Takeover
                    .verify_live_config(live_config, &crate::codex_config::get_codex_config_dir())
                    .map_err(|reason| crate::error::AppError::Config(reason.to_string()))
            },
            &verify_provider_revision,
        )
        .map_err(|error| match error {
            crate::error::AppError::Conflict(_) => "active_provider_changed",
            _ => "projection_outputs_unconfirmed",
        })?;
        verify_provider_revision().map_err(|_| "active_provider_changed")?;
        if let Some(completed) = completed.as_deref_mut() {
            *completed =
                legacy_codex_catalog_revisions().map(|revisions| LegacyCatalogPublicationStamp {
                    db: Arc::downgrade(&self.db),
                    provider_id,
                    provider_revision,
                    revisions,
                });
        }
        Ok(None)
    }

    fn verify_current_official_catalog_takeover_ownership(
        takeover_enabled: Result<bool, &'static str>,
    ) -> Result<(), &'static str> {
        if !takeover_enabled? {
            return Err("takeover_not_active");
        }
        Self::verify_current_official_catalog_live_ownership(OfficialCatalogRefreshScope::Takeover)
    }

    fn verify_current_official_catalog_live_ownership(
        scope: OfficialCatalogRefreshScope,
    ) -> Result<(), &'static str> {
        let live_config =
            crate::codex_config::read_codex_config_text().map_err(|_| "codex_config_unreadable")?;
        scope.verify_live_config(&live_config, &crate::codex_config::get_codex_config_dir())
    }

    pub(crate) async fn lock_switch_for_app(
        &self,
        app_type: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.switch_locks.lock_for_app(app_type).await
    }

    pub(crate) async fn is_switch_in_progress_for_app(&self, app_type: &str) -> bool {
        self.switch_locks.is_locked_for_app(app_type).await
    }

    /// 启动代理服务器
    pub async fn start(&self) -> Result<ProxyServerInfo, String> {
        // 1. 启动时自动设置 proxy_enabled = true
        let mut global_config = self
            .db
            .get_global_proxy_config()
            .await
            .map_err(|e| format!("获取全局代理配置失败: {e}"))?;

        if !global_config.proxy_enabled {
            global_config.proxy_enabled = true;
            self.db
                .update_global_proxy_config(global_config.clone())
                .await
                .map_err(|e| format!("更新代理总开关失败: {e}"))?;
        }

        // 2. 获取配置
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;

        // 3. 若已在运行：确保持久化状态（如需要）并返回当前信息
        if let Some(server) = self.server.read().await.as_ref() {
            let status = server.get_status().await;
            return Ok(ProxyServerInfo {
                address: status.address,
                port: status.port,
                // 无法精确取回首次启动时间，返回当前时间用于 UI 展示即可
                started_at: chrono::Utc::now().to_rfc3339(),
            });
        }

        // 4. 创建并启动服务器
        let app_handle = self.app_handle.read().await.clone();
        let server = ProxyServer::new(config.clone(), self.db.clone(), app_handle);
        let info = server
            .start()
            .await
            .map_err(|e| format!("启动代理服务器失败: {e}"))?;
        if let Err(e) = self
            .persist_ephemeral_listen_port_if_needed(&config, info.port)
            .await
        {
            let _ = server.stop().await;
            return Err(e);
        }

        // 5. 保存服务器实例
        *self.server.write().await = Some(server);

        log::info!("代理服务器已启动: {}:{}", info.address, info.port);
        Ok(info)
    }

    async fn persist_ephemeral_listen_port_if_needed(
        &self,
        config: &ProxyConfig,
        actual_port: u16,
    ) -> Result<(), String> {
        if config.listen_port != 0 {
            return Ok(());
        }

        let mut resolved_config = config.clone();
        resolved_config.listen_port = actual_port;
        self.db
            .update_proxy_config(resolved_config)
            .await
            .map_err(|e| format!("保存动态代理端口失败: {e}"))
    }

    pub async fn start_external_openai_api(&self) -> Result<ProxyServerInfo, String> {
        if let Some(server) = self.external_openai_api_server.read().await.as_ref() {
            let status = server.get_status().await;
            return Ok(ProxyServerInfo {
                address: status.address,
                port: status.port,
                started_at: chrono::Utc::now().to_rfc3339(),
            });
        }

        let profile = external_openai_api::load_profile(&self.db)
            .map_err(|e| format!("读取第三方 Agent API profile 失败: {e}"))?;
        let config = ProxyConfig {
            listen_address: external_openai_api::external_listen_address(&profile),
            listen_port: external_openai_api::external_listen_port(&profile),
            max_retries: 3,
            request_timeout: 600,
            enable_logging: true,
            live_takeover_active: false,
            streaming_first_byte_timeout: 60,
            streaming_idle_timeout: 120,
            non_streaming_timeout: 600,
        };
        let app_handle = self.app_handle.read().await.clone();
        let server =
            ProxyServer::new_external_openai_api(config.clone(), self.db.clone(), app_handle);
        let info = server
            .start()
            .await
            .map_err(|e| format!("启动第三方 Agent API 失败: {e}"))?;
        *self.external_openai_api_server.write().await = Some(server);
        log::info!("第三方 Agent API 已启动: {}:{}", info.address, info.port);
        Ok(info)
    }

    pub async fn get_external_openai_api_status(&self) -> ProxyStatus {
        if let Some(server) = self.external_openai_api_server.read().await.as_ref() {
            return server.get_status().await;
        }
        let profile = external_openai_api::load_profile(&self.db).unwrap_or_default();
        ProxyStatus {
            address: external_openai_api::external_listen_address(&profile),
            port: external_openai_api::external_listen_port(&profile),
            listener_role: Some(ProxyListenerRole::ExternalOpenAiApi),
            ..ProxyStatus::default()
        }
    }

    async fn start_before_takeover_if_ephemeral_port(&self) -> Result<bool, String> {
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;
        if config.listen_port != 0 || self.is_running().await {
            return Ok(false);
        }

        self.start().await?;
        Ok(true)
    }

    /// 启动代理服务器（带 Live 配置接管）
    pub async fn start_with_takeover(&self) -> Result<ProxyServerInfo, String> {
        // 1. 备份各应用的 Live 配置
        self.backup_live_configs().await?;

        // 2. 同步 Live 配置中的 Token 到数据库（确保代理能读到最新的 Token）
        if let Err(e) = self.sync_live_to_providers().await {
            // 同步失败时尚未写入接管配置，但备份可能包含敏感信息，尽量清理
            if let Err(clean_err) = self.db.delete_all_live_backups().await {
                log::warn!("清理 Live 备份失败: {clean_err}");
            }
            return Err(e);
        }

        // 端口 0 需要先启动代理拿到 OS 分配的真实端口，否则接管 Live 配置会写出 :0。
        let started_proxy_before_takeover =
            match self.start_before_takeover_if_ephemeral_port().await {
                Ok(started) => started,
                Err(e) => {
                    if let Err(clean_err) = self.db.delete_all_live_backups().await {
                        log::warn!("清理 Live 备份失败: {clean_err}");
                    }
                    return Err(e);
                }
            };

        // 3. 在写入接管配置之前先落盘接管标志：
        //    这样即使在接管过程中断电/kill，下次启动也能检测到并自动恢复。
        if let Err(e) = self.db.set_live_takeover_active(true).await {
            if let Err(clean_err) = self.db.delete_all_live_backups().await {
                log::warn!("清理 Live 备份失败: {clean_err}");
            }
            if started_proxy_before_takeover {
                let _ = self.stop().await;
            }
            return Err(format!("设置接管状态失败: {e}"));
        }

        // 4. 接管各应用的 Live 配置（写入代理地址，清空 Token）
        if let Err(e) = self.takeover_live_configs().await {
            // 接管失败（可能是部分写入），尝试恢复原始配置；若恢复失败则保留标志与备份，等待下次启动自动恢复。
            log::error!("接管 Live 配置失败，尝试恢复原始配置: {e}");
            match self.restore_live_configs().await {
                Ok(()) => {
                    let _ = self.db.set_live_takeover_active(false).await;
                    let _ = self.db.delete_all_live_backups().await;
                }
                Err(restore_err) => {
                    log::error!("恢复原始配置失败，将保留备份以便下次启动恢复: {restore_err}");
                }
            }
            if started_proxy_before_takeover {
                let _ = self.stop().await;
            }
            return Err(e);
        }

        // 5. 启动代理服务器
        match self.start().await {
            Ok(info) => {
                self.ensure_managed_codex_guardian_started().await;
                Ok(info)
            }
            Err(e) => {
                // 启动失败，恢复原始配置
                log::error!("代理启动失败，尝试恢复原始配置: {e}");
                match self.restore_live_configs().await {
                    Ok(()) => {
                        let _ = self.db.set_live_takeover_active(false).await;
                        let _ = self.db.delete_all_live_backups().await;
                    }
                    Err(restore_err) => {
                        log::error!("恢复原始配置失败，将保留备份以便下次启动恢复: {restore_err}");
                    }
                }
                if started_proxy_before_takeover {
                    let _ = self.stop().await;
                }
                Err(e)
            }
        }
    }

    /// 获取各应用的接管状态（是否改写该应用的 Live 配置指向本地代理）
    pub async fn get_takeover_status(&self) -> Result<ProxyTakeoverStatus, String> {
        // 从 proxy_config.enabled 读取（优先），兼容旧的 live_backup 备份检测
        let claude_enabled = self
            .db
            .get_proxy_config_for_app("claude")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let codex_enabled = self
            .db
            .get_proxy_config_for_app("codex")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let gemini_enabled = self
            .db
            .get_proxy_config_for_app("gemini")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        let grokbuild_enabled = self
            .db
            .get_proxy_config_for_app("grokbuild")
            .await
            .map(|c| c.enabled)
            .unwrap_or(false);
        // OpenCode and OpenClaw don't support proxy features, always return false
        let opencode_enabled = false;
        let openclaw_enabled = false;

        Ok(ProxyTakeoverStatus {
            claude: claude_enabled,
            codex: codex_enabled,
            gemini: gemini_enabled,
            grokbuild: grokbuild_enabled,
            opencode: opencode_enabled,
            openclaw: openclaw_enabled,
        })
    }

    /// 为指定应用开启/关闭 Live 接管
    ///
    /// - 开启：自动启动代理服务，仅接管当前 app 的 Live 配置
    /// - 关闭：仅恢复当前 app 的 Live 配置；若无其它接管，则自动停止代理服务
    pub async fn set_takeover_for_app(&self, app_type: &str, enabled: bool) -> Result<(), String> {
        let app = parse_local_proxy_app(app_type)?;
        if enabled && app == AppType::Codex {
            crate::codex_config::prewarm_codex_projection_processes().await;
        }
        let _guard = self.lock_switch_for_app(app.as_str()).await;
        self.set_takeover_with_desktop_repair(app, enabled, CodexDesktopRepair::LaunchIfClosed)
            .await
    }

    /// The caller must hold this app's switch lock through the takeover update.
    pub(crate) async fn set_takeover_for_app_after_switch_lock(
        &self,
        app: AppType,
        enabled: bool,
    ) -> Result<(), String> {
        self.set_takeover_with_desktop_repair(app, enabled, CodexDesktopRepair::ConnectExisting)
            .await
    }

    async fn set_takeover_with_desktop_repair(
        &self,
        app: AppType,
        enabled: bool,
        desktop_repair: CodexDesktopRepair,
    ) -> Result<(), String> {
        let app_type_str = app.as_str();
        if enabled && app == AppType::Codex {
            if let Some(current_id) =
                crate::settings::get_effective_current_provider(&self.db, &AppType::Codex)
                    .map_err(|error| format!("读取当前 Codex 供应商失败: {error}"))?
            {
                if let Some(provider) = self
                    .db
                    .get_provider_by_id(&current_id, "codex")
                    .map_err(|error| format!("读取当前 Codex 供应商失败: {error}"))?
                {
                    crate::services::provider::ensure_codex_managed_account_binding(&provider)
                        .map_err(|error| error.to_string())?;
                }
            }
        }

        if enabled {
            let _transition = self.takeover_transition.read().await;
            // 1) 代理服务未运行则自动启动
            if !self.is_running().await {
                if let Err(start_error) = self.start().await {
                    let listen_port = self
                        .db
                        .get_proxy_config()
                        .await
                        .map_err(|e| format!("获取代理端口失败: {e}"))?
                        .listen_port;
                    // 已死 PID 的 LISTEN 行说明端口被残留 socket 占着：先释放本产品
                    // 自己的残留子进程，再重试一次启动。
                    if let Some(stale_owner) = Self::stale_listener_owner_pid(listen_port) {
                        match self
                            .release_stale_listener_holders(stale_owner, listen_port)
                            .await
                        {
                            Ok(released) if released > 0 => {
                                if self.start().await.is_ok() {
                                    log::info!(
                                        "已释放端口 {listen_port} 的残留监听持有者（{released} 个进程），代理服务重新启动成功"
                                    );
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                log::warn!("释放端口 {listen_port} 的残留监听持有者失败: {error}")
                            }
                        }
                    }
                    if self.is_running().await {
                        log::info!("代理服务已在端口 {listen_port} 上运行，跳过端口占用判定");
                    } else {
                        match probe_proxy_port(listen_port).await {
                            PortOwnership::CompatibleInstance => {
                                log::warn!(
                                "端口 {listen_port} 已由同配置作用域、同运行协议的 CCSwitchMulti 实例占用；本实例仅复用该监听，不会终止其进程"
                            );
                                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                                "proxy_listener_ownership",
                                crate::services::recovery_outcome::RecoveryOutcomeKind::PortOwnedByCompatibleInstance,
                                crate::services::recovery_outcome::RecoverySeverity::Info,
                                app_type_str,
                            );
                                outcome.kept_fields = vec!["listener".to_string()];
                                crate::services::recovery_outcome::record_best_effort(outcome);
                            }
                            PortOwnership::UnknownOwner | PortOwnership::Unreachable => {
                                // 端口只被本进程自己的残留连接占着（没有外部监听者）：这不是
                                // “身份不明的程序”，不给用户报错、也不记录恢复结果，等连接释放
                                // 后由重试自动恢复即可（stop() 也会主动中止这些连接）。
                                if let Some(current) =
                                    crate::process_identity::current_process_identity()
                                {
                                    if crate::process_identity::port_rows_all_owned_by(
                                        listen_port,
                                        current.pid,
                                    ) {
                                        log::warn!(
                                        "端口 {listen_port} 当前只被本进程的残留连接占用，等待其释放后重试"
                                    );
                                        return Err(format!(
                                        "{PORT_OWNERSHIP_GUARD_PREFIX}: 端口 {listen_port} 只被本进程的残留连接占用，正在等待释放（原始错误: {start_error}）"
                                    ));
                                    }
                                }
                                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                                "proxy_listener_ownership",
                                crate::services::recovery_outcome::RecoveryOutcomeKind::PortOwnedByUnknownOwner,
                                crate::services::recovery_outcome::RecoverySeverity::Error,
                                app_type_str,
                            );
                                outcome.next_step =
                                    Some("changeProxyPortOrInspectOwner".to_string());
                                crate::services::recovery_outcome::record_best_effort(outcome);
                                return Err(format!(
                                "{PORT_OWNERSHIP_GUARD_PREFIX}: 代理端口 {listen_port} 的监听进程身份无法完整验证；CCSwitchMulti 不会结束或接管该进程（原始错误: {start_error}）。{}",
                                crate::process_identity::describe_port_blockers(listen_port)
                            ));
                            }
                        }
                    }
                }
            }

            // 2) 已接管则直接返回（幂等）；但如果缺少备份或占位符残留，需要重建接管
            let current_config = self
                .db
                .get_proxy_config_for_app(app_type_str)
                .await
                .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;

            let mut restore_existing_backup_before_takeover = false;
            if current_config.enabled {
                let has_backup = match self.db.get_live_backup(app_type_str).await {
                    Ok(v) => v.is_some(),
                    Err(e) => {
                        log::warn!("读取 {app_type_str} 备份失败（将继续重建接管）: {e}");
                        false
                    }
                };
                let live_matches_current_proxy =
                    match self.live_takeover_matches_current_proxy(&app).await {
                        Ok(value) => value,
                        Err(e) => {
                            log::warn!("检测 {app_type_str} 接管配置失败（将继续重建接管）: {e}");
                            false
                        }
                    };

                // 必须 backup 存在，且 live 确实指向当前代理地址，才算真接管。
                // 只看占位符会把半接管/旧端口残留误判为可复用，导致开启接管后
                // live 文件仍停留在普通供应商配置。
                if has_backup && live_matches_current_proxy {
                    // An application upgrade may change generated Codex catalog
                    // semantics while the live takeover URL remains valid. Refresh
                    // only the owned projection on the idempotent startup path so
                    // stale capability flags do not survive until a manual switch.
                    if app == AppType::Codex {
                        self.takeover_live_config_best_effort(&app).await?;
                    }
                    self.refresh_active_target_from_current_provider(&app).await;
                    self.run_post_takeover_lifecycle(&app, desktop_repair).await;
                    return Ok(());
                }
                restore_existing_backup_before_takeover = has_backup;

                log::warn!(
                    "{app_type_str} 标记为已接管，但 backup={has_backup} live_matches_current_proxy={live_matches_current_proxy}，正在重新接管并补齐 Live"
                );
            }

            // 3) 备份 Live 配置（严格：目标 app 不存在则报错）
            if restore_existing_backup_before_takeover {
                self.restore_live_config_for_app_inner(&app).await?;
            } else {
                self.backup_live_config_strict(&app).await?;

                // 4) 同步 Live Token 到数据库（仅当前 app）
                if let Err(e) = self.sync_live_to_provider(&app).await {
                    let _ = self.db.delete_live_backup(app_type_str).await;
                    return Err(e);
                }
            }

            // 5) 写入接管配置（仅当前 app）
            if let Err(e) = self.takeover_live_config_strict(&app).await {
                log::error!("{app_type_str} 接管 Live 配置失败，尝试恢复: {e}");
                match self.restore_live_config_for_app_inner(&app).await {
                    Ok(()) => {
                        // 恢复成功才清理备份，避免失败场景下丢失唯一可回滚来源
                        let _ = self.db.delete_live_backup(app_type_str).await;
                    }
                    Err(restore_err) => {
                        log::error!(
                            "{app_type_str} 恢复 Live 配置失败，将保留备份以便下次启动恢复: {restore_err}"
                        );
                    }
                }
                return Err(e);
            }

            // 6) 设置 proxy_config.enabled = true
            self.db
                .set_proxy_takeover_enabled(app_type_str, true)
                .map_err(|e| format!("设置 {app_type_str} enabled 状态失败: {e}"))?;

            // 7) 兼容旧逻辑：写入 any-of 标志（失败不影响功能）
            let _ = self.db.set_live_takeover_active(true).await;

            self.refresh_active_target_from_current_provider(&app).await;

            // 8) Warn if the current provider is official (risk of account ban via proxy)
            if let Ok(Some(current_id)) =
                crate::settings::get_effective_current_provider(&self.db, &app)
            {
                if let Ok(Some(provider)) = self.db.get_provider_by_id(&current_id, app_type_str) {
                    if provider.category.as_deref() == Some("official")
                        && !crate::services::provider::official_provider_supports_proxy_takeover(
                            &app, &provider,
                        )
                    {
                        if let Some(handle) = self.app_handle.read().await.as_ref() {
                            let _ = handle.emit(
                                "proxy-official-warning",
                                serde_json::json!({
                                    "appType": app_type_str,
                                    "providerName": provider.name,
                                }),
                            );
                        }
                    }
                }
            }

            self.run_post_takeover_lifecycle(&app, desktop_repair).await;

            return Ok(());
        }

        // 关闭接管：检查 enabled 状态
        let current_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;

        if !current_config.enabled {
            if app == AppType::Codex {
                self.on_codex_takeover_disabled(true).await;
            }
            return Ok(()); // 未接管，幂等返回
        }

        log::info!(
            "set_takeover_for_app 正在关闭 {app_type_str} takeover：source=proxy_toggle_or_command"
        );

        // 1) 恢复 Live 配置
        //
        // 必须走 with_fallback 版本：备份 → SSOT → 清理占位符 的三层兜底。
        // 简版 restore_live_config_for_app 在备份缺失时会静默 Ok(())，
        // 留下接管时写入的占位符（代理地址/PROXY_MANAGED token），客户端无法工作。
        self.restore_live_config_for_app_with_fallback_inner(&app)
            .await?;

        // 2) 删除该 app 的备份（避免长期存储敏感 Token）
        self.db
            .delete_live_backup(app_type_str)
            .await
            .map_err(|e| format!("删除 {app_type_str} Live 备份失败: {e}"))?;

        // 3) 设置 proxy_config.enabled = false
        self.db
            .set_proxy_takeover_enabled(app_type_str, false)
            .map_err(|e| format!("清除 {app_type_str} enabled 状态失败: {e}"))?;
        if app == AppType::Codex {
            self.on_codex_takeover_disabled(false).await;
        }

        // 4) 清除该应用的健康状态（关闭代理时重置队列状态）
        self.db
            .clear_provider_health_for_app(app_type_str)
            .await
            .map_err(|e| format!("清除 {app_type_str} 健康状态失败: {e}"))?;

        self.stop_if_no_takeover().await
    }

    /// Safely replace a verified previous CCSwitchMulti listener and restore takeover.
    ///
    /// This is intentionally stricter than a generic "kill port owner" action: the
    /// listener must still belong to the exact same executable as this process, and
    /// its PID/start time are revalidated immediately before termination.
    /// 一个监听 socket 可能在创建它的进程退出后仍然存活：另一个存活进程持有该
    /// handle 的复制品（本机已复现：把监听 socket 复制给子进程后杀掉父进程，TCP 表
    /// 里的 LISTEN 行仍指向已死的父 PID，bind 报 10048）。此时按 PID 既无法核验也
    /// 无法终止，只能释放**本产品自己的**残留子进程，其它进程继续 fail-closed。
    pub(crate) async fn release_stale_listener_holders(
        &self,
        owner_pid: u32,
        port: u16,
    ) -> Result<u32, String> {
        let install_dir = crate::process_identity::current_executable_path().and_then(|path| {
            path.parent()
                .map(|parent| parent.to_string_lossy().to_string())
        });
        let children = crate::process_identity::child_processes_of(owner_pid);
        let mut released = 0u32;
        for child in children {
            if !crate::process_identity::is_product_helper_image(
                &child.name,
                &child.executable_path,
                install_dir.as_deref(),
            ) {
                log::warn!(
                    "残留监听 PID {owner_pid} 的子进程 {}（{}）不属于本产品，拒绝终止",
                    child.pid,
                    child.name
                );
                continue;
            }
            let Some(identity) = crate::process_identity::process_identity(child.pid) else {
                continue;
            };
            if identity.pid != child.pid {
                continue;
            }
            match crate::process_identity::terminate_verified_process(&identity) {
                Ok(()) => {
                    released = released.saturating_add(1);
                    log::warn!(
                        "已终止残留监听持有子进程 {}（{}），用于释放端口 {port}",
                        child.pid,
                        child.name
                    );
                }
                Err(error) => log::warn!("终止残留监听持有子进程 {} 失败: {error}", child.pid),
            }
        }
        if released > 0 {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                match crate::process_identity::tcp_listener_owner_pid(port) {
                    None => break,
                    Some(pid) if pid != owner_pid => break,
                    _ if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await
                    }
                    _ => break,
                }
            }
        }
        Ok(released)
    }

    /// 端口当前的 LISTEN 行是否指向一个已经退出的 PID（残留监听）。
    pub(crate) fn stale_listener_owner_pid(port: u16) -> Option<u32> {
        let owner = crate::process_identity::tcp_listener_owner_pid(port)?;
        // 判定标准是“这个 PID 是否还存在”，而不是 OpenProcess 的错误码：进程刚被终止时
        // 可能返回 ERROR_GEN_FAILURE(31)，实测就是这样漏掉了一次残留释放。
        if crate::process_identity::process_exists(owner) {
            None
        } else {
            Some(owner)
        }
    }

    /// 残留监听被释放后端口已经变空：直接完成接管恢复。
    async fn complete_forced_recovery_without_owner_under_switch_lock(
        &self,
        app: &AppType,
        port: u16,
        desktop_repair: CodexDesktopRepair,
    ) -> Result<ForcedPortRecoveryResult, String> {
        self.set_takeover_with_desktop_repair(app.clone(), true, desktop_repair)
            .await?;
        let running = self.is_running().await;
        let live_matches = self.live_takeover_matches_current_proxy(app).await?;
        if !running || !live_matches {
            return Err(format!(
                "端口 {port} 已释放，但接管校验失败：proxy_running={running}, live_matches={live_matches}"
            ));
        }
        Ok(ForcedPortRecoveryResult {
            app_type: app.as_str().to_string(),
            port,
            released_pid: None,
            takeover_restored: true,
        })
    }
    pub async fn force_release_proxy_port_and_restore_takeover(
        &self,
        app_type: &str,
    ) -> Result<ForcedPortRecoveryResult, String> {
        let app = parse_local_proxy_app(app_type)?;
        if app == AppType::Codex {
            crate::codex_config::prewarm_codex_projection_processes().await;
        }
        let _guard = self.lock_switch_for_app(app.as_str()).await;
        self.recover_listener_under_switch_lock(app, true, CodexDesktopRepair::LaunchIfClosed)
            .await
    }

    async fn recover_listener_under_switch_lock(
        &self,
        app: AppType,
        restart_current_listener: bool,
        desktop_repair: CodexDesktopRepair,
    ) -> Result<ForcedPortRecoveryResult, String> {
        let port = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理端口失败: {e}"))?
            .listen_port;
        let mut released_pid = None;

        if let Some(owner_pid) = crate::process_identity::tcp_listener_owner_pid(port) {
            let current = crate::process_identity::current_process_identity()
                .ok_or_else(|| "无法读取当前 CCSM 进程身份，已拒绝强制恢复".to_string())?;
            let owner = match crate::process_identity::process_identity_result(owner_pid) {
                Ok(owner) => owner,
                Err(identity_error) => {
                    // 创建者已退出、LISTEN 行仍在 = socket 句柄活在别的进程里。
                    // 先释放本产品自己的残留子进程；端口真正空出来后按“端口已释放”
                    // 继续恢复接管，不再把用户卡在无法解除的错误上。
                    if !crate::process_identity::process_exists(owner_pid) {
                        match self.release_stale_listener_holders(owner_pid, port).await {
                            Ok(released)
                                if released > 0
                                    && crate::process_identity::tcp_listener_owner_pid(port)
                                        .is_none() =>
                            {
                                log::warn!(
                                    "端口 {port} 的残留监听（PID {owner_pid} 已退出）已释放：终止了 {released} 个本产品残留子进程"
                                );
                                return self
                                    .complete_forced_recovery_without_owner_under_switch_lock(
                                        &app,
                                        port,
                                        desktop_repair,
                                    )
                                    .await;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                log::warn!("释放端口 {port} 的残留监听持有者失败: {error}")
                            }
                        }
                    }
                    // 读不到对端进程身份时必须保持 fail-closed（既不能核验、也
                    // 没有权限终止），但要把「到底是谁、为什么读不到」讲清楚，
                    // 否则现场只能看到一个无法排查的错误。
                    let status_note = match read_proxy_status_payload(port).await {
                        Some(payload) => format!(
                            "该端口仍在响应 CCSM /status（app={}, version={}, listener_role={}）",
                            payload
                                .get("app")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown"),
                            payload
                                .get("version")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown"),
                            payload
                                .get("listener_role")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown"),
                        ),
                        None => "该端口没有响应 CCSM /status".to_string(),
                    };
                    return Err(format!(
                        "无法读取端口 {port} 的监听进程身份（PID {owner_pid}：{}），已拒绝强制恢复；{status_note}。{}",
                        identity_error.detail(),
                        crate::process_identity::describe_port_blockers(port)
                    ));
                }
            };

            let expected_config_scope = crate::process_identity::config_scope_fingerprint();
            let verified_previous_ccswitch_listener = match read_proxy_status_payload(port).await {
                Some(payload) => proxy_status_matches_previous_ccswitch_instance(
                    &payload,
                    port,
                    &owner,
                    &expected_config_scope,
                ),
                None => false,
            };
            match classify_forced_port_recovery_target(
                &current,
                &owner,
                verified_previous_ccswitch_listener,
            ) {
                ForcedPortRecoveryTarget::CurrentProcess => {
                    // The current process is holding the port. Stop its own
                    // proxy server so restore-takeover can bind the port again;
                    // otherwise start() sees its own listener as an owner and
                    // refuses with portOwnedByUnknownOwner.
                    if restart_current_listener && self.is_running().await {
                        self.stop()
                            .await
                            .map_err(|error| format!("释放当前代理端口 {port} 失败: {error}"))?;
                    }
                }
                ForcedPortRecoveryTarget::ForeignOwner => {
                    return Err(format!(
                        "端口 {port} 由其他程序占用（PID {}，路径 {}），CCSM 不会终止该进程",
                        owner.pid, owner.executable_path
                    ));
                }
                ForcedPortRecoveryTarget::VerifiedPreviousInstance => {
                    let owner_before_stop =
                        crate::process_identity::tcp_listener_owner_pid(port)
                            .ok_or_else(|| format!("端口 {port} 的监听进程已变化，请重新检测"))?;
                    let identity_before_stop =
                        crate::process_identity::process_identity(owner_before_stop)
                            .ok_or_else(|| format!("无法再次读取端口 {port} 的监听进程身份"))?;
                    if owner_before_stop != owner.pid || !owner.matches(&identity_before_stop) {
                        return Err(format!(
                            "端口 {port} 的监听进程在确认后发生变化，已拒绝强制恢复"
                        ));
                    }
                    crate::process_identity::terminate_verified_process(&owner)?;
                    released_pid = Some(owner.pid);

                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                    loop {
                        match crate::process_identity::tcp_listener_owner_pid(port) {
                            None => break,
                            Some(pid) if tokio::time::Instant::now() < deadline => {
                                if pid != owner.pid {
                                    return Err(format!(
                                        "旧 CCSM 退出后端口 {port} 被新的进程 PID {pid} 占用，已停止恢复"
                                    ));
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                            Some(pid) => {
                                return Err(format!(
                                    "等待旧 CCSM 释放端口 {port} 超时，当前监听 PID {pid}"
                                ));
                            }
                        }
                    }
                }
            }
        }

        self.set_takeover_with_desktop_repair(app.clone(), true, desktop_repair)
            .await?;
        let running = self.is_running().await;
        let live_matches = self.live_takeover_matches_current_proxy(&app).await?;
        if !running || !live_matches {
            return Err(format!(
                "端口 {port} 已处理，但接管校验失败：proxy_running={running}, live_matches={live_matches}"
            ));
        }

        Ok(ForcedPortRecoveryResult {
            app_type: app.as_str().to_string(),
            port,
            released_pid,
            takeover_restored: true,
        })
    }

    /// Restore the configured shared listener when a live takeover remains
    /// enabled but this process is no longer serving that port.
    ///
    /// The existing force-release path performs the process identity checks. It
    /// may only terminate a verified previous CCSM listener; unknown owners keep
    /// their port and surface an error for the fixed manual control.
    pub async fn restore_configured_proxy_listener(
        &self,
    ) -> Result<Option<ForcedPortRecoveryResult>, String> {
        if self.is_running().await {
            return Ok(None);
        }

        let takeover = self.get_takeover_status().await?;
        let Some(app) = configured_listener_recovery_app(&takeover) else {
            return Ok(None);
        };

        if app == AppType::Codex {
            crate::codex_config::prewarm_codex_projection_processes().await;
        }
        let _guard = self.lock_switch_for_app(app.as_str()).await;
        let enabled = self
            .db
            .get_proxy_config_for_app(app.as_str())
            .await
            .map_err(|error| format!("读取 {} 接管状态失败: {error}", app.as_str()))?
            .enabled;
        if !enabled || self.is_running().await {
            return Ok(None);
        }

        self.recover_listener_under_switch_lock(app, false, CodexDesktopRepair::ConnectExisting)
            .await
            .map(Some)
    }

    /// Keep the configured local-proxy port owned while a live takeover is on.
    /// The task is intentionally best-effort: startup and manual recovery share
    /// the same transactional recovery method, while a foreign process remains
    /// fail-closed and is logged once per distinct error instead of being killed.
    pub fn start_configured_listener_guard(&self) {
        let service = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_failure: Option<String> = None;

            loop {
                interval.tick().await;
                match service.restore_configured_proxy_listener().await {
                    Ok(Some(result)) => {
                        last_failure = None;
                        log::info!(
                            "自动恢复代理监听成功: app={}, port={}, released_pid={:?}",
                            result.app_type,
                            result.port,
                            result.released_pid
                        );
                    }
                    Ok(None) => {
                        last_failure = None;
                    }
                    Err(error) => {
                        if last_failure.as_deref() != Some(error.as_str()) {
                            log::warn!("代理监听守护无法恢复配置端口: {error}");
                            last_failure = Some(error);
                        }
                    }
                }
                service.retry_pending_takeover_restore().await;
            }
        });
    }

    /// Recheck persisted startup intent under the same lock used by manual
    /// shutdown, including the handoff from a blocked activation to its retry.
    pub(crate) async fn restore_takeover_at_startup(&self, app_type: &str) -> Result<bool, String> {
        let app = parse_local_proxy_app(app_type)?;
        if app == AppType::Codex {
            crate::codex_config::prewarm_codex_projection_processes().await;
        }
        let _guard = self.lock_switch_for_app(app.as_str()).await;
        let config = self
            .db
            .get_proxy_config_for_app(app.as_str())
            .await
            .map_err(|error| format!("读取 {app_type} 接管状态失败: {error}"))?;
        if !config.enabled {
            return Ok(false);
        }
        if let Err(error) = self
            .set_takeover_for_app_after_switch_lock(app.clone(), true)
            .await
        {
            if let Err(clear_error) = self
                .set_takeover_for_app_after_switch_lock(app, false)
                .await
            {
                log::error!("清除 {app_type} 代理状态失败: {clear_error}");
            }
            if is_port_ownership_guard_error(&error) {
                self.schedule_pending_takeover_restore(app_type, PENDING_TAKEOVER_RESTORE_WINDOW)
                    .await;
            }
            return Err(error);
        }
        Ok(true)
    }

    /// 记录一个「端口释放后自动恢复接管」意图。
    ///
    /// 只有端口占用类失败才会走到这里：其它失败（配置损坏、备份缺失等）重复
    /// 重试没有意义，仍然由启动流程一次性报错。
    async fn schedule_pending_takeover_restore(&self, app_type: &str, window: std::time::Duration) {
        let mut pending = self.pending_takeover_restore.lock().await;
        let deadline = std::time::Instant::now() + window;
        match pending.as_mut() {
            Some(existing) if existing.app_type == app_type => {
                existing.deadline = deadline;
                existing.last_error = None;
            }
            _ => {
                *pending = Some(PendingTakeoverRestore {
                    app_type: app_type.to_string(),
                    deadline,
                    attempts: 0,
                    last_error: None,
                });
            }
        }
        log::warn!(
            "端口被占用：已登记 {app_type} 的自动恢复接管意图，窗口 {:?}",
            window
        );
    }

    async fn clear_pending_takeover_restore(&self) -> Option<String> {
        self.pending_takeover_restore
            .lock()
            .await
            .take()
            .map(|pending| pending.app_type)
    }

    /// 每 5 秒由监听守护调用一次；在窗口期内重试端口占用导致的启动恢复失败。
    async fn retry_pending_takeover_restore(&self) {
        let app_type = {
            self.pending_takeover_restore
                .lock()
                .await
                .as_ref()
                .map(|pending| pending.app_type.clone())
        };
        let Some(app) = app_type.and_then(|app_type| parse_local_proxy_app(&app_type).ok()) else {
            return;
        };
        if app == AppType::Codex {
            crate::codex_config::prewarm_codex_projection_processes().await;
        }
        let _guard = self.lock_switch_for_app(app.as_str()).await;
        let pending = {
            self.pending_takeover_restore
                .lock()
                .await
                .as_ref()
                .filter(|pending| pending.app_type == app.as_str())
                .cloned()
        };
        let Some(pending) = pending else {
            return;
        };

        if self.is_running().await {
            self.clear_pending_takeover_restore().await;
            return;
        }

        if std::time::Instant::now() >= pending.deadline {
            self.clear_pending_takeover_restore().await;
            log::error!(
                "{} 的自动恢复接管已超时（累计尝试 {} 次），停止重试；最后一次错误: {}",
                pending.app_type,
                pending.attempts,
                pending.last_error.as_deref().unwrap_or("unknown")
            );
            let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                "startup_takeover_restore",
                crate::services::recovery_outcome::RecoveryOutcomeKind::StartupTakeoverFailed,
                crate::services::recovery_outcome::RecoverySeverity::Error,
                pending.app_type,
            );
            outcome.lost_fields = vec!["takeover".to_string()];
            outcome.next_step = Some("openLogsOrRetryTakeover".to_string());
            crate::services::recovery_outcome::record_best_effort(outcome);
            return;
        }

        match self.set_takeover_for_app_after_switch_lock(app, true).await {
            Ok(()) => {
                self.clear_pending_takeover_restore().await;
                log::info!(
                    "端口释放后已自动恢复 {} 的代理接管（累计尝试 {} 次）",
                    pending.app_type,
                    pending.attempts + 1
                );
                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                    "startup_takeover_restore",
                    crate::services::recovery_outcome::RecoveryOutcomeKind::StartupTakeoverRestored,
                    crate::services::recovery_outcome::RecoverySeverity::Info,
                    pending.app_type.clone(),
                );
                outcome.kept_fields = vec!["takeover".to_string()];
                crate::services::recovery_outcome::record_best_effort(outcome);
                crate::services::recovery_outcome::resolve_port_busy_outcomes(&pending.app_type);
            }
            Err(error) => {
                let mut slot = self.pending_takeover_restore.lock().await;
                if let Some(existing) = slot.as_mut() {
                    if existing.app_type == pending.app_type {
                        existing.attempts = existing.attempts.saturating_add(1);
                        let first_seen = existing.last_error.is_none();
                        existing.last_error = Some(error.clone());
                        if first_seen {
                            log::warn!(
                                "自动恢复 {} 的代理接管仍然失败，将继续重试: {error}",
                                pending.app_type
                            );
                        }
                    }
                }
            }
        }
    }

    /// 在 provider 切换锁内关闭单个 app 的代理接管。
    ///
    /// 调用方已经持有锁，因此这里直接执行恢复、清备份和停服判断。
    // ProviderService 已经持有 app 切换锁时使用；只关闭当前 app 的接管态，
    // 避免再次调用公开 takeover API 导致同一把锁重入死锁。
    pub(crate) async fn disable_takeover_for_app_after_switch_lock(
        &self,
        app: &AppType,
    ) -> Result<(), String> {
        let app_type_str = app.as_str();
        let current_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} 配置失败: {e}"))?;
        let has_backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?
            .is_some();
        let live_taken_over = self.detect_takeover_in_live_config_for_app(app);

        if !current_config.enabled && !has_backup && !live_taken_over {
            return Ok(());
        }

        log::info!(
            "provider switch 正在关闭 {app_type_str} takeover：source=official_switch enabled={} has_backup={} live_taken_over={}",
            current_config.enabled,
            has_backup,
            live_taken_over
        );

        self.restore_live_config_for_app_with_fallback_inner(app)
            .await?;

        self.db
            .delete_live_backup(app_type_str)
            .await
            .map_err(|e| format!("删除 {app_type_str} Live 备份失败: {e}"))?;

        self.db
            .set_proxy_takeover_enabled(app_type_str, false)
            .map_err(|e| format!("清除 {app_type_str} enabled 状态失败: {e}"))?;
        if *app == AppType::Codex {
            self.on_codex_takeover_disabled(false).await;
        }

        self.db
            .clear_provider_health_for_app(app_type_str)
            .await
            .map_err(|e| format!("清除 {app_type_str} 健康状态失败: {e}"))?;

        self.stop_if_no_takeover().await
    }

    /// 在 ProviderService 已经持有 app 切换锁时启用单应用接管，并切到指定 provider。
    ///
    /// 这个方法专门服务 Codex 的 Chat Completions/本地多路路由 provider：这些 provider 不能
    /// 被直接写入 Codex live config，否则 Codex 会把 `/responses` 拼到真实上游导致 404。
    /// 调用方必须已经持有 `switch_locks`，避免和普通接管/切换流程互相覆盖 live config。
    pub(crate) async fn takeover_app_and_switch_provider_after_switch_lock(
        &self,
        app_type: &AppType,
        provider_id: &str,
        desktop_repair: CodexDesktopRepair,
    ) -> Result<Option<ActivationProjection>, String> {
        let _transition = self.takeover_transition.read().await;
        let app_type_str = app_type.as_str();
        let previous_current = crate::settings::get_effective_current_provider(&self.db, app_type)
            .map_err(|e| format!("读取当前 provider 失败: {e}"))?;

        if !self.is_running().await {
            self.start().await?;
        }

        let current_config = self
            .db
            .get_proxy_config_for_app(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} 接管配置失败: {e}"))?;
        let has_backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?
            .is_some();
        let live_matches_current_proxy = self
            .live_takeover_matches_current_proxy(app_type)
            .await
            .unwrap_or(false);

        if !current_config.enabled || !has_backup || !live_matches_current_proxy {
            if has_backup {
                self.restore_live_config_for_app_inner(app_type).await?;
            } else {
                self.backup_live_config_strict(app_type).await?;
                if let Err(e) = self.sync_live_to_provider(app_type).await {
                    let _ = self.db.delete_live_backup(app_type_str).await;
                    return Err(e);
                }
            }
        }

        self.db
            .set_current_provider(app_type_str, provider_id)
            .map_err(|e| format!("更新当前 provider 失败: {e}"))?;
        crate::settings::set_current_provider(app_type, Some(provider_id))
            .map_err(|e| format!("更新本地当前 provider 失败: {e}"))?;

        let projection = match self.takeover_live_config_strict_inner(app_type, true).await {
            Ok(projection) => projection,
            Err(e) => {
                if let Some(previous_id) = previous_current.as_deref() {
                    let _ = self.db.set_current_provider(app_type_str, previous_id);
                    let _ = crate::settings::set_current_provider(app_type, Some(previous_id));
                }
                let _ = self.restore_live_config_for_app_inner(app_type).await;
                return Err(e);
            }
        };
        let provider = self
            .db
            .get_provider_by_id(provider_id, app_type_str)
            .map_err(|e| format!("读取目标 provider 失败: {e}"))?
            .ok_or_else(|| format!("provider 不存在: {provider_id}"))?;
        self.update_live_backup_from_provider_inner(app_type_str, &provider)
            .await?;

        self.db
            .set_proxy_takeover_enabled(app_type_str, true)
            .map_err(|e| format!("设置 {app_type_str} 接管状态失败: {e}"))?;
        let _ = self.db.set_live_takeover_active(true).await;

        if let Some(server) = self.server.read().await.as_ref() {
            server
                .set_active_target(app_type_str, &provider.id, &provider.name)
                .await;
        }

        if let Err(e) = self
            .verify_takeover_activation_after_write(app_type, provider_id)
            .await
        {
            if let Some(previous_id) = previous_current.as_deref() {
                let _ = self.db.set_current_provider(app_type_str, previous_id);
                let _ = crate::settings::set_current_provider(app_type, Some(previous_id));
            }
            let _ = self.db.set_proxy_takeover_enabled(app_type_str, false);
            let _ = self.restore_live_config_for_app_inner(app_type).await;
            return Err(e);
        }

        self.run_post_takeover_lifecycle(app_type, desktop_repair)
            .await;
        Ok(projection)
    }

    pub fn disable_takeover_for_app_sync(&self, app_type: &AppType) -> Result<(), String> {
        let app_type_str = app_type.as_str();
        futures::executor::block_on(self.restore_live_config_for_app_with_fallback_inner(app_type))
            .map_err(|e| format!("恢复 {app_type_str} Live 配置失败: {e}"))?;
        futures::executor::block_on(self.db.delete_live_backup(app_type_str))
            .map_err(|e| format!("删除 {app_type_str} Live 备份失败: {e}"))?;

        self.db
            .set_proxy_takeover_enabled(app_type_str, false)
            .map_err(|e| format!("清除 {app_type_str} enabled 状态失败: {e}"))?;

        futures::executor::block_on(self.db.clear_provider_health_for_app(app_type_str))
            .map_err(|e| format!("清除 {app_type_str} 健康状态失败: {e}"))?;
        let _ = futures::executor::block_on(self.db.set_live_takeover_active(false));
        Ok(())
    }

    async fn sync_live_to_provider(&self, app_type: &AppType) -> Result<(), String> {
        let live_config = match app_type {
            AppType::Claude => self.read_claude_live()?,
            AppType::Codex => self.read_codex_live()?,
            AppType::Gemini => self.read_gemini_live()?,
            AppType::GrokBuild => self.read_grok_live()?,
            _ => return Err("该应用不支持代理功能".to_string()),
        };

        self.sync_live_config_to_provider(app_type, &live_config)
            .await
    }

    async fn sync_live_config_to_provider(
        &self,
        app_type: &AppType,
        live_config: &Value,
    ) -> Result<(), String> {
        match app_type {
            AppType::Claude => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Claude)
                        .map_err(|e| format!("获取 Claude 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "claude")
                    {
                        if let Some(env) = live_config.get("env").and_then(|v| v.as_object()) {
                            let token_pair = [
                                "ANTHROPIC_AUTH_TOKEN",
                                "ANTHROPIC_API_KEY",
                                "OPENROUTER_API_KEY",
                                "OPENAI_API_KEY",
                            ]
                            .into_iter()
                            .find_map(|key| {
                                env.get(key)
                                    .and_then(|v| v.as_str())
                                    .map(|s| (key, s.trim()))
                            })
                            .filter(|(_, token)| {
                                !token.is_empty() && *token != PROXY_TOKEN_PLACEHOLDER
                            });

                            if let Some((token_key, token)) = token_pair {
                                let env_obj = provider
                                    .settings_config
                                    .get_mut("env")
                                    .and_then(|v| v.as_object_mut());

                                match env_obj {
                                    Some(obj) => {
                                        if token_key == "ANTHROPIC_AUTH_TOKEN"
                                            || token_key == "ANTHROPIC_API_KEY"
                                        {
                                            let mut updated = false;
                                            if obj.contains_key("ANTHROPIC_AUTH_TOKEN") {
                                                obj.insert(
                                                    "ANTHROPIC_AUTH_TOKEN".to_string(),
                                                    json!(token),
                                                );
                                                updated = true;
                                            }
                                            if obj.contains_key("ANTHROPIC_API_KEY") {
                                                obj.insert(
                                                    "ANTHROPIC_API_KEY".to_string(),
                                                    json!(token),
                                                );
                                                updated = true;
                                            }
                                            if !updated {
                                                obj.insert(token_key.to_string(), json!(token));
                                            }
                                        } else {
                                            obj.insert(token_key.to_string(), json!(token));
                                        }
                                    }
                                    None => {
                                        // 至少写入一份可用的 Token
                                        if provider.settings_config.is_null() {
                                            provider.settings_config = json!({});
                                        }

                                        if let Some(root) = provider.settings_config.as_object_mut()
                                        {
                                            root.insert(
                                                "env".to_string(),
                                                json!({ token_key: token }),
                                            );
                                        } else {
                                            log::warn!(
                                                "Claude provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                            );
                                        }
                                    }
                                }

                                if let Err(e) = self.db.update_provider_settings_config(
                                    "claude",
                                    &provider_id,
                                    &provider.settings_config,
                                ) {
                                    log::warn!("同步 Claude Token 到数据库失败: {e}");
                                } else {
                                    log::info!(
                                        "已同步 Claude Token 到数据库 (provider: {provider_id})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            AppType::Codex => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Codex)
                        .map_err(|e| format!("获取 Codex 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "codex")
                    {
                        // The built-in official row is a routing capability, not
                        // a credential store. Its auth must remain empty even
                        // when the live Codex login uses OPENAI_API_KEY mode.
                        if crate::proxy::providers::is_codex_official_provider(&provider) {
                            return Ok(());
                        }
                        if let Some(token) = live_config
                            .get("auth")
                            .and_then(|v| v.get("OPENAI_API_KEY"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && *s != PROXY_TOKEN_PLACEHOLDER)
                        {
                            if let Some(auth_obj) = provider
                                .settings_config
                                .get_mut("auth")
                                .and_then(|v| v.as_object_mut())
                            {
                                auth_obj.insert("OPENAI_API_KEY".to_string(), json!(token));
                            } else {
                                if provider.settings_config.is_null() {
                                    provider.settings_config = json!({});
                                }

                                if let Some(root) = provider.settings_config.as_object_mut() {
                                    root.insert(
                                        "auth".to_string(),
                                        json!({ "OPENAI_API_KEY": token }),
                                    );
                                } else {
                                    log::warn!(
                                        "Codex provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                    );
                                }
                            }

                            if let Err(e) = self.db.update_provider_settings_config(
                                "codex",
                                &provider_id,
                                &provider.settings_config,
                            ) {
                                log::warn!("同步 Codex Token 到数据库失败: {e}");
                            } else {
                                log::info!("已同步 Codex Token 到数据库 (provider: {provider_id})");
                            }
                        }
                    }
                }
            }
            AppType::Gemini => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::Gemini)
                        .map_err(|e| format!("获取 Gemini 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "gemini")
                    {
                        if let Some(token) = live_config
                            .get("env")
                            .and_then(|v| v.get("GEMINI_API_KEY"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && *s != PROXY_TOKEN_PLACEHOLDER)
                        {
                            if let Some(env_obj) = provider
                                .settings_config
                                .get_mut("env")
                                .and_then(|v| v.as_object_mut())
                            {
                                env_obj.insert("GEMINI_API_KEY".to_string(), json!(token));
                            } else {
                                if provider.settings_config.is_null() {
                                    provider.settings_config = json!({});
                                }

                                if let Some(root) = provider.settings_config.as_object_mut() {
                                    root.insert(
                                        "env".to_string(),
                                        json!({ "GEMINI_API_KEY": token }),
                                    );
                                } else {
                                    log::warn!(
                                        "Gemini provider settings_config 格式异常（非对象），跳过写入 Token (provider: {provider_id})"
                                    );
                                }
                            }

                            if let Err(e) = self.db.update_provider_settings_config(
                                "gemini",
                                &provider_id,
                                &provider.settings_config,
                            ) {
                                log::warn!("同步 Gemini Token 到数据库失败: {e}");
                            } else {
                                log::info!(
                                    "已同步 Gemini Token 到数据库 (provider: {provider_id})"
                                );
                            }
                        }
                    }
                }
            }
            AppType::GrokBuild => {
                let provider_id =
                    crate::settings::get_effective_current_provider(&self.db, &AppType::GrokBuild)
                        .map_err(|e| format!("获取 Grok Build 当前供应商失败: {e}"))?;

                if let Some(provider_id) = provider_id {
                    if let Ok(Some(mut provider)) =
                        self.db.get_provider_by_id(&provider_id, "grokbuild")
                    {
                        let live_config_toml = live_config
                            .get("config")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(token) =
                            crate::grok_config::extract_inline_api_key(live_config_toml)
                        {
                            if !token.is_empty() && token != PROXY_TOKEN_PLACEHOLDER {
                                if let Some(provider_config) = provider
                                    .settings_config
                                    .get("config")
                                    .and_then(Value::as_str)
                                {
                                    let updated =
                                        crate::grok_config::update_api_key(provider_config, &token)
                                            .map_err(|e| {
                                                format!("更新 Grok Build API Key 失败: {e}")
                                            })?;
                                    provider.settings_config["config"] = json!(updated);
                                    self.db
                                        .update_provider_settings_config(
                                            "grokbuild",
                                            &provider_id,
                                            &provider.settings_config,
                                        )
                                        .map_err(|e| {
                                            format!("同步 Grok Build Token 到数据库失败: {e}")
                                        })?;
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        Ok(())
    }

    async fn sync_live_to_providers(&self) -> Result<(), String> {
        if let Ok(live_config) = self.read_claude_live() {
            self.sync_live_config_to_provider(&AppType::Claude, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_codex_live() {
            self.sync_live_config_to_provider(&AppType::Codex, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_gemini_live() {
            self.sync_live_config_to_provider(&AppType::Gemini, &live_config)
                .await?;
        }

        if let Ok(live_config) = self.read_grok_live() {
            self.sync_live_config_to_provider(&AppType::GrokBuild, &live_config)
                .await?;
        }

        log::info!("Live 配置 Token 同步完成");
        Ok(())
    }

    /// 停止代理服务器
    pub async fn stop(&self) -> Result<(), String> {
        if self.stop_listener().await? {
            Ok(())
        } else {
            Err("代理服务器未运行".to_string())
        }
    }

    pub(crate) async fn stop_if_no_takeover(&self) -> Result<(), String> {
        let _transition = self.takeover_transition.write().await;
        let any_enabled = self
            .db
            .is_live_takeover_active()
            .await
            .map_err(|e| format!("检查接管状态失败: {e}"))?;
        if !any_enabled {
            if let Err(error) = self.stop_listener().await {
                log::warn!("无应用接管时停止代理服务失败: {error}");
            }
        }
        Ok(())
    }

    async fn stop_listener(&self) -> Result<bool, String> {
        if let Some(server) = self.server.write().await.take() {
            server
                .stop()
                .await
                .map_err(|e| format!("停止代理服务器失败: {e}"))?;

            // 停止时设置 proxy_enabled = false
            let mut global_config = self
                .db
                .get_global_proxy_config()
                .await
                .map_err(|e| format!("获取全局代理配置失败: {e}"))?;

            if global_config.proxy_enabled {
                global_config.proxy_enabled = false;
                if let Err(e) = self.db.update_global_proxy_config(global_config).await {
                    log::warn!("更新代理总开关失败: {e}");
                }
            }

            log::info!("代理服务器已停止");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Refresh a CCSwitchMulti-owned Codex catalog on application startup only
    /// while Codex takeover is enabled. A stale generated-catalog pointer in
    /// Live config is not ownership proof after takeover has been disabled, so
    /// it must never trigger a new projection into the user's catalog.
    pub(crate) async fn reconcile_codex_owned_projection_on_startup(&self) -> Result<bool, String> {
        let _guard = self.lock_switch_for_app(AppType::Codex.as_str()).await;
        let takeover_config = self
            .db
            .get_proxy_config_for_app(AppType::Codex.as_str())
            .await
            .map_err(|error| format!("读取 Codex 启动接管状态失败: {error}"))?;
        if !takeover_config.enabled {
            log::debug!("Codex 接管未启用，跳过启动时自有模型目录对账");
            return Ok(false);
        }

        let live_config = self.read_codex_live()?;
        let config_text = live_config
            .get("config")
            .and_then(Value::as_str)
            .unwrap_or("");
        let generated_path = crate::codex_config::get_codex_model_catalog_path();
        if crate::codex_config::resolve_cc_switch_catalog_path(config_text, &generated_path)
            .is_none()
        {
            return Ok(false);
        }

        self.takeover_live_config_best_effort(&AppType::Codex)
            .await?;
        Ok(true)
    }

    /// 停止代理服务器（恢复 Live 配置，用户手动关闭时使用）
    ///
    /// 会清除 settings 表中的代理状态，下次启动不会自动恢复。
    pub async fn stop_with_restore(&self) -> Result<(), String> {
        // Activation takes its app switch lock before the transition lock.
        // Hold all four app locks until restoration and backup retirement
        // finish so a new activation cannot be erased by this shutdown.
        let _switch_guards = self.lock_takeover_apps().await;
        let _transition = self.takeover_transition.write().await;
        self.clear_pending_takeover_restore().await;

        // 1. 停止代理服务器（即使未运行也继续执行恢复逻辑）
        if let Err(e) = self.stop().await {
            log::warn!("停止代理服务器失败（将继续恢复 Live 配置）: {e}");
        }

        // 2. 恢复原始 Live 配置
        self.restore_live_configs_under_switch_locks(
            LiveRestorePolicy::PreserveCurrentUnownedWhenDisabled,
        )
        .await?;

        // Retain each backup until its authoritative takeover flag is cleared.
        let mut errors = Vec::new();
        for app in TAKEOVER_APPS {
            let app_type = app.as_str();
            if let Err(e) = self.db.set_proxy_takeover_enabled(app_type, false) {
                errors.push(format!("清除 {app_type} enabled 状态失败: {e}"));
                continue;
            }
            if app == AppType::Codex {
                self.on_codex_takeover_disabled(false).await;
            }
            if let Err(e) = self.db.delete_live_backup(app_type).await {
                errors.push(format!("删除 {app_type} 备份失败: {e}"));
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("；"));
        }

        // 6. 重置健康状态（让健康徽章恢复为正常）
        self.db
            .clear_all_provider_health()
            .await
            .map_err(|e| format!("重置健康状态失败: {e}"))?;

        // 注意：不清除故障转移队列和开关状态，保留供下次开启代理时使用
        log::info!("代理已停止，Live 配置已恢复");
        Ok(())
    }

    /// 停止代理服务器（恢复 Live 配置，但保留 settings 表中的代理状态）
    ///
    /// 用于程序正常退出时，保留代理状态以便下次启动时自动恢复
    pub async fn stop_with_restore_keep_state(&self) -> Result<(), String> {
        // 1. 停止代理服务器（即使未运行也继续执行恢复逻辑）
        if let Err(e) = self.stop().await {
            log::warn!("停止代理服务器失败（将继续恢复 Live 配置）: {e}");
        }

        // 2. 恢复原始 Live 配置
        self.restore_live_configs().await?;

        // 3. 更新 proxy_config 表中的 live_takeover_active 标志（兼容旧版）
        //    注意：保留 proxy_config.enabled 状态，下次启动时自动恢复
        if let Ok(mut config) = self.db.get_proxy_config().await {
            config.live_takeover_active = false;
            let _ = self.db.update_proxy_config(config).await;
        }

        // 4. 保留仍启用自动接管的干净备份。下次启动会在写回代理占位符前
        //    继续使用它；如果此时删除，启动中断或历史占位符残留就只能退回
        //    Provider SSOT，用户自己的 MCP、审批与项目字段会失去唯一完整来源。
        //    已禁用接管的应用不再需要恢复点，删除备份以避免长期保留凭据。
        for (app_type_str, app_type) in [
            ("claude", AppType::Claude),
            ("codex", AppType::Codex),
            ("gemini", AppType::Gemini),
            ("grokbuild", AppType::GrokBuild),
        ] {
            let enabled = self
                .db
                .get_proxy_config_for_app(app_type_str)
                .await
                .map(|config| config.enabled)
                .unwrap_or(false);
            if enabled {
                if let Err(error) = self.ensure_clean_live_backup_for_app(&app_type).await {
                    log::error!(
                        "退出时无法保留 {app_type_str} 干净 Live 备份；已停用该应用的自动接管，避免下次启动覆盖用户配置: {error}"
                    );
                    let _ = self.db.set_proxy_takeover_enabled(app_type_str, false);
                }
            } else if let Err(error) = self.db.delete_live_backup(app_type_str).await {
                log::warn!("删除 {app_type_str} Live 备份失败: {error}");
            }
        }

        // 5. 重置健康状态
        self.db
            .clear_all_provider_health()
            .await
            .map_err(|e| format!("重置健康状态失败: {e}"))?;

        log::info!("代理已停止，Live 配置已恢复（保留代理状态，下次启动将自动恢复）");
        Ok(())
    }

    /// 备份各应用的 Live 配置
    async fn backup_live_configs(&self) -> Result<(), String> {
        // Claude
        if let Ok(config) = self.read_claude_live() {
            // 跳过已被代理接管的 Live：避免把代理占位符当作"原始 Live"存进备份槽。
            // 否则下次 start_with_takeover 在异常历史状态下（Live 已是占位符）再次
            // 调用本函数，会用代理配置覆盖一个原本正常的备份；之后 stop 恢复时
            // 即便走到备份路径也会把代理占位符再写回 Live，永久卡在 127.0.0.1:15721。
            if Self::live_has_proxy_placeholder_for_app(&AppType::Claude, &config) {
                log::warn!("claude Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?;
                self.db
                    .save_live_backup("claude", &json_str)
                    .await
                    .map_err(|e| format!("备份 Claude 配置失败: {e}"))?;
            }
        }

        // Codex
        if let Ok(config) = self.read_codex_live() {
            if Self::live_has_proxy_placeholder_for_app(&AppType::Codex, &config) {
                log::warn!("codex Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let config = Self::capture_live_backup_catalog(&AppType::Codex, config)?;
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Codex 配置失败: {e}"))?;
                self.db
                    .save_live_backup("codex", &json_str)
                    .await
                    .map_err(|e| format!("备份 Codex 配置失败: {e}"))?;
            }
        }

        // Gemini
        if let Ok(config) = self.read_gemini_live() {
            if Self::live_has_proxy_placeholder_for_app(&AppType::Gemini, &config) {
                log::warn!("gemini Live 已被代理接管，不备份（避免把代理配置固化进备份槽）；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Gemini 配置失败: {e}"))?;
                self.db
                    .save_live_backup("gemini", &json_str)
                    .await
                    .map_err(|e| format!("备份 Gemini 配置失败: {e}"))?;
            }
        }

        // Grok Build
        if let Ok(config) = self.read_grok_live() {
            if Self::live_has_proxy_placeholder_for_app(&AppType::GrokBuild, &config) {
                log::warn!("grokbuild Live 已被代理接管，不备份；下次 stop 会从 SSOT 重建 Live");
            } else {
                let json_str = serde_json::to_string(&config)
                    .map_err(|e| format!("序列化 Grok Build 配置失败: {e}"))?;
                self.db
                    .save_live_backup("grokbuild", &json_str)
                    .await
                    .map_err(|e| format!("备份 Grok Build 配置失败: {e}"))?;
            }
        }

        log::info!("已备份所有应用的 Live 配置");
        Ok(())
    }

    /// 备份指定应用的 Live 配置（严格模式：目标配置不存在则返回错误）
    async fn backup_live_config_strict(&self, app_type: &AppType) -> Result<(), String> {
        let (app_type_str, config) = match app_type {
            AppType::Claude => ("claude", self.read_claude_live()?),
            AppType::Codex => ("codex", self.read_codex_live()?),
            AppType::Gemini => ("gemini", self.read_gemini_live()?),
            AppType::GrokBuild => ("grokbuild", self.read_grok_live()?),
            _ => return Err("该应用不支持代理功能".to_string()),
        };

        // Live 已是占位符时不能把它当作原始配置保存；但严格备份也不能在
        // 没有任何干净备份时返回成功，否则接管会在没有恢复点的情况下继续。
        if Self::live_has_proxy_placeholder_for_app(app_type, &config) {
            log::warn!(
                "{app_type_str} Live 已被代理接管；保留已有干净备份，缺失时从当前 Provider 重建"
            );
            return self
                .ensure_clean_live_backup_for_app_locked(app_type)
                .await
                .map(|_| ());
        }

        let config = Self::capture_live_backup_catalog(app_type, config)?;
        let json_str = serde_json::to_string(&config)
            .map_err(|e| format!("序列化 {app_type_str} 配置失败: {e}"))?;
        self.db
            .save_live_backup(app_type_str, &json_str)
            .await
            .map_err(|e| format!("备份 {app_type_str} 配置失败: {e}"))?;

        Ok(())
    }

    async fn ensure_clean_live_backup_for_app(&self, app_type: &AppType) -> Result<bool, String> {
        let _guard = self.switch_locks.lock_for_app(app_type.as_str()).await;
        self.ensure_clean_live_backup_for_app_locked(app_type).await
    }

    /// 调用方必须持有对应应用的切换锁，或者处于尚未进入并发切换的严格备份路径。
    async fn ensure_clean_live_backup_for_app_locked(
        &self,
        app_type: &AppType,
    ) -> Result<bool, String> {
        let app_type_str = app_type.as_str();
        if let Some(backup) = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取 {app_type_str} Live 备份失败: {e}"))?
        {
            if let Ok(config) = serde_json::from_str::<Value>(&backup.original_config) {
                if !Self::live_has_proxy_placeholder_for_app(app_type, &config) {
                    return Ok(false);
                }
            }
        }

        let live_backup = self
            .read_live_config_for_app(app_type)
            .ok()
            .filter(|config| !Self::live_has_proxy_placeholder_for_app(app_type, config))
            .and_then(|config| Self::capture_live_backup_catalog(app_type, config).ok());
        if let Some(config) = live_backup {
            let json = serde_json::to_string(&config)
                .map_err(|e| format!("序列化 {app_type_str} 配置失败: {e}"))?;
            self.db
                .save_live_backup(app_type_str, &json)
                .await
                .map_err(|e| format!("备份 {app_type_str} 配置失败: {e}"))?;
            return Ok(true);
        }

        let provider = self.require_current_provider_for_app(app_type)?;
        self.update_live_backup_from_provider_inner(app_type_str, &provider)
            .await?;
        let backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("读取重建后的 {app_type_str} Live 备份失败: {e}"))?
            .ok_or_else(|| format!("{app_type_str} Live 备份重建后仍不存在"))?;
        let config: Value = serde_json::from_str(&backup.original_config)
            .map_err(|e| format!("解析重建后的 {app_type_str} Live 备份失败: {e}"))?;
        if Self::live_has_proxy_placeholder_for_app(app_type, &config) {
            return Err(format!("{app_type_str} Live 备份重建后仍包含代理占位符"));
        }
        Ok(true)
    }

    fn read_live_config_for_app(&self, app_type: &AppType) -> Result<Value, String> {
        match app_type {
            AppType::Claude => self.read_claude_live(),
            AppType::Codex => self.read_codex_live(),
            AppType::Gemini => self.read_gemini_live(),
            AppType::GrokBuild => self.read_grok_live(),
            _ => Err("该应用不支持代理功能".to_string()),
        }
    }

    /// 构造写入 Live 的回环代理地址，并拒绝旧的非回环监听配置
    async fn build_proxy_urls(&self) -> Result<(String, String), String> {
        let config = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;

        let connect_host =
            crate::proxy::listener_address::takeover_listen_ip(&config.listen_address)?.to_string();
        let connect_host_for_url = if connect_host.contains(':') && !connect_host.starts_with('[') {
            format!("[{connect_host}]")
        } else {
            connect_host
        };

        let mut listen_port = config.listen_port;
        if let Some(server) = self.server.read().await.as_ref() {
            let status = server.get_status().await;
            if status.running {
                listen_port = status.port;
            }
        }
        if listen_port == 0 {
            return Err("代理监听端口为 0，但代理服务器尚未运行，无法生成接管地址".to_string());
        }

        let proxy_origin = format!("http://{}:{}", connect_host_for_url, listen_port);
        let proxy_url = proxy_origin.clone();
        let proxy_codex_base_url = format!("{}/v1", proxy_origin.trim_end_matches('/'));

        Ok((proxy_url, proxy_codex_base_url))
    }

    /// Grok Build live 是否具备可接管的自定义模型表。
    ///
    /// 官方态 live（Grok CLI 自带 OAuth 登录、无 `[model.*]` 表）没有注入
    /// 占位符的落点：Grok CLI 以「config 是否为空」区分官方 OAuth / 自定义
    /// 供应商两种模式，表达不出「官方 OAuth + 自定义 base_url」。官方供应商
    /// 的接管能力门见 `official_provider_supports_proxy_takeover`（按应用逐个
    /// 开，目前仅 Codex），调用方应跳过接管或直接报错。官方态的用量统计由
    /// `session_usage_grokbuild` 从会话日志导入，不依赖代理。
    fn grok_live_config_supports_takeover(config: &Value) -> bool {
        config
            .get("config")
            .and_then(Value::as_str)
            .and_then(crate::grok_config::extract_model_config)
            .is_some()
    }

    fn apply_grok_takeover_fields(config: &mut Value, proxy_base_url: &str) -> Result<(), String> {
        let config_toml = config
            .get("config")
            .and_then(Value::as_str)
            .ok_or_else(|| "Grok Build 配置缺少 config 字段".to_string())?;
        let updated = crate::grok_config::apply_proxy_takeover(
            config_toml,
            proxy_base_url,
            PROXY_TOKEN_PLACEHOLDER,
        )
        .map_err(|e| format!("更新 Grok Build 接管配置失败: {e}"))?;
        config["config"] = json!(updated);
        Ok(())
    }

    /// 接管各应用的 Live 配置（写入代理地址）
    ///
    /// 代理服务器的路由已经根据 API 端点自动区分应用类型：
    /// - `/v1/messages` → Claude
    /// - `/v1/chat/completions`, `/v1/responses` → Codex
    /// - `/v1beta/*` → Gemini
    ///
    /// 因此不需要在 URL 中添加应用前缀。
    async fn takeover_live_configs(&self) -> Result<(), String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        // Claude: 修改 ANTHROPIC_BASE_URL，使用占位符替代真实 Token（代理会注入真实 Token）
        if let Ok(mut live_config) = self.read_claude_live() {
            let claude_provider = self.require_current_provider_for_app(&AppType::Claude)?;
            let claude_provider = self.claude_provider_with_effective_settings(&claude_provider)?;
            Self::apply_claude_takeover_fields_for_provider(
                &mut live_config,
                &proxy_url,
                &claude_provider,
            );
            self.write_claude_live(&live_config)?;
            log::info!("Claude Live 配置已接管，代理地址: {proxy_url}");
        }

        // Codex: project the selected provider through the local Responses endpoint.
        if let Ok(mut live_config) = self.read_codex_live() {
            // 1. 修改 auth.json 中的 OPENAI_API_KEY（使用占位符）
            if let Some(auth) = live_config.get_mut("auth").and_then(|v| v.as_object_mut()) {
                auth.insert("OPENAI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
            }

            // 2. 修改 config.toml 中的 base_url
            let config_str = live_config
                .get("config")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let codex_provider = self
                .get_current_provider_for_app(&AppType::Codex)
                .ok()
                .flatten();
            let providers_by_id = self.codex_providers_by_id()?;
            let updated_config =
                Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
                    config_str,
                    &proxy_codex_base_url,
                    codex_provider.as_ref(),
                    Some(&providers_by_id),
                    None,
                    self.codex_respect_system_proxy_enabled(),
                )?;
            live_config["config"] = json!(updated_config);
            Self::sync_codex_model_catalog_projection_flag(
                &mut live_config,
                codex_provider.as_ref(),
            );

            self.write_codex_takeover_live_for_provider(&live_config, codex_provider.as_ref())?;
            log::info!("Codex Live 配置已接管，代理地址: {proxy_codex_base_url}");
        }

        // Gemini: 修改 GOOGLE_GEMINI_BASE_URL，使用占位符替代真实 Token（代理会注入真实 Token）
        if let Ok(mut live_config) = self.read_gemini_live() {
            if let Some(env) = live_config.get_mut("env").and_then(|v| v.as_object_mut()) {
                env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(&proxy_url));
                // 使用占位符，避免显示缺少 key 的警告
                env.insert("GEMINI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
            } else {
                live_config["env"] = json!({
                    "GOOGLE_GEMINI_BASE_URL": &proxy_url,
                    "GEMINI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                });
            }
            self.write_gemini_live(&live_config)?;
            log::info!("Gemini Live 配置已接管，代理地址: {proxy_url}");
        }

        // Grok Build: keep its own provider namespace while reusing Responses forwarding.
        if let Ok(mut live_config) = self.read_grok_live() {
            if Self::grok_live_config_supports_takeover(&live_config) {
                Self::apply_grok_takeover_fields(&mut live_config, &proxy_grok_base_url)?;
                self.write_grok_live(&live_config)?;
                log::info!("Grok Build Live 配置已接管，代理地址: {proxy_grok_base_url}");
            } else {
                log::info!("Grok Build Live 处于官方登录态（无自定义模型表），跳过代理接管");
            }
        }

        Ok(())
    }

    /// 接管指定应用的 Live 配置（严格模式：目标配置不存在则返回错误）
    async fn takeover_live_config_strict(&self, app_type: &AppType) -> Result<(), String> {
        self.takeover_live_config_strict_inner(app_type, false)
            .await
            .map(|_| ())
    }

    async fn takeover_live_config_strict_inner(
        &self,
        app_type: &AppType,
        capture_activation: bool,
    ) -> Result<Option<ActivationProjection>, String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));
        let mut activation_projection = None;

        match app_type {
            AppType::Claude => {
                let mut live_config = self.read_claude_live()?;
                let claude_provider = self.require_current_provider_for_app(&AppType::Claude)?;
                let claude_provider =
                    self.claude_provider_with_effective_settings(&claude_provider)?;
                Self::apply_claude_takeover_fields_for_provider(
                    &mut live_config,
                    &proxy_url,
                    &claude_provider,
                );
                self.write_claude_live(&live_config)?;
                log::info!("Claude Live 配置已接管，代理地址: {proxy_url}");
            }
            AppType::Codex => {
                let mut live_config = self.read_codex_live()?;
                let codex_provider = self.require_current_provider_for_app(&AppType::Codex)?;
                let providers_by_id = self.codex_providers_by_id()?;
                Self::apply_codex_takeover_fields_for_provider(
                    &mut live_config,
                    &proxy_codex_base_url,
                    &codex_provider,
                    Some(&providers_by_id),
                    self.codex_respect_system_proxy_enabled(),
                )?;

                activation_projection = self.write_codex_takeover_live_for_activation(
                    &live_config,
                    &codex_provider,
                    capture_activation,
                    None,
                )?;
                log::info!("Codex Live 配置已接管，代理地址: {proxy_codex_base_url}");
            }
            AppType::Gemini => {
                let mut live_config = self.read_gemini_live()?;

                if let Some(env) = live_config.get_mut("env").and_then(|v| v.as_object_mut()) {
                    env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(&proxy_url));
                    env.insert("GEMINI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
                } else {
                    live_config["env"] = json!({
                        "GOOGLE_GEMINI_BASE_URL": &proxy_url,
                        "GEMINI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                    });
                }

                self.write_gemini_live(&live_config)?;
                log::info!("Gemini Live 配置已接管，代理地址: {proxy_url}");
            }
            AppType::GrokBuild => {
                let mut live_config = self.read_grok_live()?;
                if !Self::grok_live_config_supports_takeover(&live_config) {
                    return Err(
                        "Grok Build 当前为官方登录态（无自定义模型表），官方供应商不支持代理接管 \
                         (Grok Build is using the official login without a custom model table; \
                         official providers cannot be taken over by the proxy)"
                            .to_string(),
                    );
                }
                Self::apply_grok_takeover_fields(&mut live_config, &proxy_grok_base_url)?;
                self.write_grok_live(&live_config)?;
                log::info!("Grok Build Live 配置已接管，代理地址: {proxy_grok_base_url}");
            }
            _ => return Err("该应用不支持代理功能".to_string()),
        }

        Ok(activation_projection)
    }

    /// 接管指定应用的 Live 配置（尽力而为：配置不存在/读取失败则跳过）
    async fn takeover_live_config_best_effort(&self, app_type: &AppType) -> Result<(), String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        match app_type {
            AppType::Claude => {
                if let Ok(mut live_config) = self.read_claude_live() {
                    let claude_provider = self
                        .get_current_provider_for_app(&AppType::Claude)
                        .ok()
                        .flatten();
                    if let Some(provider) = claude_provider.as_ref() {
                        let provider = self.claude_provider_with_effective_settings(provider)?;
                        Self::apply_claude_takeover_fields_for_provider(
                            &mut live_config,
                            &proxy_url,
                            &provider,
                        );
                    } else {
                        Self::apply_claude_takeover_fields_with_policy(
                            &mut live_config,
                            &proxy_url,
                            ClaudeTakeoverAuthPolicy::PreserveExistingOrAuthToken,
                        );
                    }
                    let _ = self.write_claude_live(&live_config);
                }
            }
            AppType::Codex => {
                if let Ok(mut live_config) = self.read_codex_live() {
                    if let Some(auth) = live_config.get_mut("auth").and_then(|v| v.as_object_mut())
                    {
                        auth.insert("OPENAI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
                    }

                    let config_str = live_config
                        .get("config")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let codex_provider = self
                        .get_current_provider_for_app(&AppType::Codex)
                        .ok()
                        .flatten();
                    let providers_by_id = self.codex_providers_by_id()?;
                    let updated_config =
                        Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
                            config_str,
                            &proxy_codex_base_url,
                            codex_provider.as_ref(),
                            Some(&providers_by_id),
                            None,
                            self.codex_respect_system_proxy_enabled(),
                        )?;
                    live_config["config"] = json!(updated_config);
                    Self::sync_codex_model_catalog_projection_flag(
                        &mut live_config,
                        codex_provider.as_ref(),
                    );

                    self.write_codex_takeover_live_for_provider(
                        &live_config,
                        codex_provider.as_ref(),
                    )?;
                }
            }
            AppType::Gemini => {
                if let Ok(mut live_config) = self.read_gemini_live() {
                    if let Some(env) = live_config.get_mut("env").and_then(|v| v.as_object_mut()) {
                        env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(&proxy_url));
                        env.insert("GEMINI_API_KEY".to_string(), json!(PROXY_TOKEN_PLACEHOLDER));
                    } else {
                        live_config["env"] = json!({
                            "GOOGLE_GEMINI_BASE_URL": &proxy_url,
                            "GEMINI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                        });
                    }

                    let _ = self.write_gemini_live(&live_config);
                }
            }
            AppType::GrokBuild => {
                if let Ok(mut live_config) = self.read_grok_live() {
                    if Self::grok_live_config_supports_takeover(&live_config) {
                        Self::apply_grok_takeover_fields(&mut live_config, &proxy_grok_base_url)?;
                        let _ = self.write_grok_live(&live_config);
                    } else {
                        log::info!(
                            "Grok Build Live 处于官方登录态（无自定义模型表），跳过代理接管"
                        );
                    }
                }
            }
            _ => {}
        }

        Ok(())
    }

    async fn restore_live_config_for_app_inner(&self, app_type: &AppType) -> Result<(), String> {
        match app_type {
            AppType::Claude => {
                if let Ok(Some(backup)) = self.db.get_live_backup("claude").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Claude 备份失败: {e}"))?;
                    self.write_claude_live(&config)?;
                    log::info!("Claude Live 配置已恢复");
                }
            }
            AppType::Codex => {
                if let Ok(Some(backup)) = self.db.get_live_backup("codex").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Codex 备份失败: {e}"))?;
                    self.write_codex_live(&config)?;
                    log::info!("Codex Live 配置已恢复");
                }
            }
            AppType::Gemini => {
                if let Ok(Some(backup)) = self.db.get_live_backup("gemini").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Gemini 备份失败: {e}"))?;
                    self.write_gemini_live(&config)?;
                    log::info!("Gemini Live 配置已恢复");
                }
            }
            AppType::GrokBuild => {
                if let Ok(Some(backup)) = self.db.get_live_backup("grokbuild").await {
                    let config: Value = serde_json::from_str(&backup.original_config)
                        .map_err(|e| format!("解析 Grok Build 备份失败: {e}"))?;
                    self.write_grok_live(&config)?;
                    log::info!("Grok Build Live 配置已恢复");
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// 恢复原始 Live 配置
    async fn restore_live_configs(&self) -> Result<(), String> {
        self.restore_live_configs_with_policy(LiveRestorePolicy::RestoreBackup)
            .await
    }

    async fn restore_live_configs_with_policy(
        &self,
        policy: LiveRestorePolicy,
    ) -> Result<(), String> {
        let _switch_guards = self.lock_takeover_apps().await;
        self.restore_live_configs_under_switch_locks(policy).await
    }

    async fn lock_takeover_apps(&self) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let mut guards = Vec::with_capacity(TAKEOVER_APPS.len());
        for app in TAKEOVER_APPS {
            guards.push(self.switch_locks.lock_for_app(app.as_str()).await);
        }
        guards
    }

    async fn restore_live_configs_under_switch_locks(
        &self,
        policy: LiveRestorePolicy,
    ) -> Result<(), String> {
        let mut errors = Vec::new();

        for app_type in TAKEOVER_APPS {
            if let Err(e) = self
                .restore_live_config_under_switch_lock(&app_type, policy)
                .await
            {
                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                    "live_config_recovery",
                    crate::services::recovery_outcome::RecoveryOutcomeKind::UnrecoverableUserTables,
                    crate::services::recovery_outcome::RecoverySeverity::Error,
                    app_type.as_str(),
                );
                outcome.lost_fields = vec!["liveConfig".to_string()];
                outcome.next_step = Some("openLogsOrRestoreUserBackup".to_string());
                crate::services::recovery_outcome::record_best_effort(outcome);
                errors.push(e);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("；"))
        }
    }

    #[cfg(test)]
    async fn restore_live_config_for_app_with_policy(
        &self,
        app_type: &AppType,
        policy: LiveRestorePolicy,
    ) -> Result<(), String> {
        let _guard = self.switch_locks.lock_for_app(app_type.as_str()).await;
        self.restore_live_config_under_switch_lock(app_type, policy)
            .await
    }

    async fn restore_live_config_under_switch_lock(
        &self,
        app_type: &AppType,
        policy: LiveRestorePolicy,
    ) -> Result<(), String> {
        // A previous takeover backup can outlive the takeover itself. Evaluate
        // both persisted and live ownership under the app's switch lock.
        let preserve_unowned = match policy {
            LiveRestorePolicy::RestoreBackup => false,
            LiveRestorePolicy::PreserveCurrentUnowned => true,
            LiveRestorePolicy::PreserveCurrentUnownedWhenDisabled => {
                let app = app_type.as_str();
                let (enabled, _) = self
                    .db
                    .try_get_proxy_flags_sync(app)
                    .map_err(|error| format!("读取 {app} 接管状态失败: {error}"))?;
                !enabled
            }
        };
        if preserve_unowned && self.current_unowned_live_can_be_preserved(app_type) {
            log::debug!(
                "{} current Live is valid and unowned; preserving it during restore",
                app_type.as_str()
            );
            return Ok(());
        }
        self.restore_live_config_for_app_with_fallback_inner(app_type)
            .await
    }

    fn current_unowned_live_can_be_preserved(&self, app_type: &AppType) -> bool {
        let config = if matches!(app_type, AppType::Gemini) {
            // The ordinary env reader is intentionally permissive. Preservation
            // requires a strict candidate, with ownership checked against that
            // same observed text. Parsing errors can contain credentials, so
            // use only the result and leave diagnostics to existing recovery.
            let Ok(text) = std::fs::read_to_string(crate::gemini_config::get_gemini_env_path())
            else {
                return false;
            };
            let Ok(env) = crate::gemini_config::parse_env_file_strict(&text) else {
                return false;
            };
            crate::gemini_config::env_to_json(&env)
        } else {
            let Ok(config) = self.read_live_config_for_app(app_type) else {
                return false;
            };
            config
        };
        // Live readers validate file syntax. Also require supported containers
        // before treating absence of a proxy marker as a healthy configuration.
        let valid_shape = match app_type {
            AppType::Claude => config
                .as_object()
                .is_some_and(|root| root.get("env").is_none_or(Value::is_object)),
            AppType::Codex => {
                config.get("auth").is_some_and(Value::is_object)
                    && config.get("config").is_some_and(Value::is_string)
            }
            AppType::Gemini => config.get("env").is_some_and(Value::is_object),
            AppType::GrokBuild => {
                config
                    .get("config")
                    .and_then(Value::as_str)
                    .is_some_and(|text| {
                        crate::grok_config::is_official_live_config(text)
                            || crate::grok_config::validate_config_toml(text).is_ok()
                    })
            }
            _ => false,
        };
        valid_shape && !Self::live_has_proxy_placeholder_for_app(app_type, &config)
    }

    pub(crate) async fn restore_live_config_for_app_with_fallback_inner(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        let app_type_str = app_type.as_str();

        // 1) 优先从 Live 备份恢复（这是"原始 Live"的唯一可靠来源）
        let backup = self
            .db
            .get_live_backup(app_type_str)
            .await
            .map_err(|e| format!("获取 {app_type_str} Live 备份失败: {e}"))?;
        if let Some(backup) = backup {
            let config: Value = serde_json::from_str(&backup.original_config)
                .map_err(|e| format!("解析 {app_type_str} 备份失败: {e}"))?;

            // 备份若是代理占位符（异常历史：上次 stop 失败导致 Live 留在了代理状态，
            // 下次接管时又被错误地备份成"原始 Live"），不能直接用 — 否则 stop 后
            // Live 永远卡在 127.0.0.1:15721。落到下面的 SSOT 兜底重建。
            if Self::live_has_proxy_placeholder_for_app(app_type, &config) {
                log::warn!(
                    "{app_type_str} 备份本身已是代理占位符（异常历史状态），跳过备份，改走 SSOT 重建 Live"
                );
            } else {
                self.write_live_config_for_app(app_type, &config)?;
                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                    "live_config_recovery",
                    crate::services::recovery_outcome::RecoveryOutcomeKind::HealthyBackupRestored,
                    crate::services::recovery_outcome::RecoverySeverity::Info,
                    app_type_str,
                );
                outcome.kept_fields = vec!["liveConfig".to_string()];
                crate::services::recovery_outcome::record_best_effort(outcome);
                log::info!("{app_type_str} Live 配置已从备份恢复");
                return Ok(());
            }
        }

        // 2) 兜底：备份缺失，但 Live 仍包含接管占位符（异常退出/历史 bug 场景）
        if !self.detect_takeover_in_live_config_for_app(app_type) {
            return Ok(());
        }

        // 2.1) 优先从 SSOT（当前供应商）重建 Live（比"清理字段"更可用）
        match self.restore_live_from_ssot_for_app(app_type) {
            Ok(true) => {
                let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                    "live_config_recovery",
                    crate::services::recovery_outcome::RecoveryOutcomeKind::LivePreservedProviderRepaired,
                    crate::services::recovery_outcome::RecoverySeverity::Warning,
                    app_type_str,
                );
                outcome.kept_fields = vec!["provider".to_string()];
                outcome.lost_fields = vec!["userTables".to_string()];
                outcome.next_step = Some("reviewRecoveryResults".to_string());
                crate::services::recovery_outcome::record_best_effort(outcome);
                log::info!("{app_type_str} Live 配置已从 SSOT 恢复（无备份兜底）");
                return Ok(());
            }
            Ok(false) => {
                log::warn!(
                    "{app_type_str} Live 备份缺失，且无法从 SSOT 恢复，将尝试清理接管占位符"
                );
            }
            Err(e) => {
                log::error!(
                    "{app_type_str} Live 备份缺失，SSOT 恢复失败，将尝试清理接管占位符: {e}"
                );
            }
        }

        // 2.2) 最后兜底：尽力清理占位符与本地代理地址，避免长期卡在代理占位符状态
        if let Err(error) = self.cleanup_takeover_placeholders_in_live_for_app(app_type) {
            let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
                "live_config_recovery",
                crate::services::recovery_outcome::RecoveryOutcomeKind::UnrecoverableUserTables,
                crate::services::recovery_outcome::RecoverySeverity::Error,
                app_type_str,
            );
            outcome.lost_fields = vec!["liveConfig".to_string()];
            outcome.next_step = Some("openLogsOrRestoreUserBackup".to_string());
            crate::services::recovery_outcome::record_best_effort(outcome);
            return Err(error);
        }
        let mut outcome = crate::services::recovery_outcome::RecoveryOutcome::for_app(
            "live_config_recovery",
            crate::services::recovery_outcome::RecoveryOutcomeKind::ProviderOnlyRestored,
            crate::services::recovery_outcome::RecoverySeverity::Warning,
            app_type_str,
        );
        outcome.kept_fields = vec!["provider".to_string()];
        outcome.lost_fields = vec!["userTables".to_string()];
        outcome.next_step = Some("openLogsOrRestoreUserBackup".to_string());
        crate::services::recovery_outcome::record_best_effort(outcome);
        log::info!("{app_type_str} Live 接管占位符已清理（无备份兜底）");
        Ok(())
    }

    fn write_live_config_for_app(&self, app_type: &AppType, config: &Value) -> Result<(), String> {
        match app_type {
            AppType::Claude => self.write_claude_live(config),
            AppType::Codex => self.write_codex_live(config),
            AppType::Gemini => self.write_gemini_live(config),
            AppType::GrokBuild => self.write_grok_live(config),
            _ => Err("该应用不支持代理功能".to_string()),
        }
    }

    pub fn detect_takeover_in_live_config_for_app(&self, app_type: &AppType) -> bool {
        match app_type {
            AppType::Claude => match self.read_claude_live() {
                Ok(config) => Self::is_claude_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::Codex => match self.read_codex_live() {
                Ok(config) => Self::is_codex_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::Gemini => match self.read_gemini_live() {
                Ok(config) => Self::is_gemini_live_taken_over(&config),
                Err(_) => false,
            },
            AppType::GrokBuild => match self.read_grok_live() {
                Ok(config) => Self::is_grok_live_taken_over(&config),
                Err(_) => false,
            },
            _ => false,
        }
    }

    /// 当 Live 备份缺失时，尝试用 SSOT（当前供应商）写回 Live，以解除占位符接管。
    ///
    /// 返回值：
    /// - Ok(true)：已成功写回
    /// - Ok(false)：缺少当前供应商/供应商不存在/供应商本身含占位符，无法写回
    fn restore_live_from_ssot_for_app(&self, app_type: &AppType) -> Result<bool, String> {
        let current_id = crate::settings::get_effective_current_provider(&self.db, app_type)
            .map_err(|e| format!("获取 {app_type:?} 当前供应商失败: {e}"))?;

        let Some(current_id) = current_id else {
            return Ok(false);
        };

        let providers = self
            .db
            .get_all_providers(app_type.as_str())
            .map_err(|e| format!("读取 {app_type:?} 供应商列表失败: {e}"))?;

        let Some(provider) = providers.get(&current_id) else {
            return Ok(false);
        };

        // 供应商配置本身含接管占位符时不可写回（历史异常：接管期间 Live 被
        // 误导入成了供应商）。写回只会把占位符固化进 Live；返回 Ok(false)
        // 让调用方落到"清理占位符"兜底。
        if Self::live_has_proxy_placeholder_for_app(app_type, &provider.settings_config) {
            log::warn!(
                "{app_type:?} 当前供应商配置含代理接管占位符（疑似接管期间被导入的残留），跳过 SSOT 写回，改走占位符清理"
            );
            return Ok(false);
        }

        write_live_with_common_config(self.db.as_ref(), app_type, provider)
            .map_err(|e| format!("写入 {app_type:?} Live 配置失败: {e}"))?;

        Ok(true)
    }

    fn cleanup_takeover_placeholders_in_live_for_app(
        &self,
        app_type: &AppType,
    ) -> Result<(), String> {
        match app_type {
            AppType::Claude => self.cleanup_claude_takeover_placeholders_in_live(),
            AppType::Codex => self.cleanup_codex_takeover_placeholders_in_live(),
            AppType::Gemini => self.cleanup_gemini_takeover_placeholders_in_live(),
            AppType::GrokBuild => self.cleanup_grok_takeover_placeholders_in_live(),
            _ => Ok(()),
        }
    }

    fn is_local_proxy_url(url: &str) -> bool {
        let url = url.trim();
        if !url.starts_with("http://") {
            return false;
        }
        let rest = &url["http://".len()..];
        rest.starts_with("127.0.0.1")
            || rest.starts_with("localhost")
            || rest.starts_with("0.0.0.0")
            || rest.starts_with("[::1]")
            || rest.starts_with("[::]")
            || rest.starts_with("::1")
            || rest.starts_with("::")
    }

    fn proxy_urls_match(actual: &str, expected: &str) -> bool {
        actual.trim().trim_end_matches('/') == expected.trim().trim_end_matches('/')
    }

    fn codex_config_has_base_url_matching(
        config_text: &str,
        predicate: impl Fn(&str) -> bool,
    ) -> bool {
        let Ok(doc) = toml::from_str::<toml::Value>(config_text) else {
            return false;
        };

        let active_provider = doc
            .get("model_provider")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty());

        if let Some(provider_id) = active_provider {
            if provider_id.eq_ignore_ascii_case("openai")
                && doc
                    .get("openai_base_url")
                    .and_then(|value| value.as_str())
                    .is_some_and(&predicate)
            {
                return true;
            }

            if doc
                .get("model_providers")
                .and_then(|value| value.get(provider_id))
                .and_then(|value| value.get("base_url"))
                .and_then(|value| value.as_str())
                .is_some_and(&predicate)
            {
                return true;
            }
        }

        if active_provider.is_none()
            && doc
                .get("openai_base_url")
                .and_then(|value| value.as_str())
                .is_some_and(&predicate)
        {
            return true;
        }

        doc.get("base_url")
            .and_then(|value| value.as_str())
            .is_some_and(predicate)
    }

    async fn live_takeover_matches_current_proxy(
        &self,
        app_type: &AppType,
    ) -> Result<bool, String> {
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_grok_base_url = format!("{}/grokbuild/v1", proxy_url.trim_end_matches('/'));

        match app_type {
            AppType::Claude => {
                let config = self.read_claude_live()?;
                let base_url_matches = config
                    .get("env")
                    .and_then(|value| value.get("ANTHROPIC_BASE_URL"))
                    .and_then(|value| value.as_str())
                    .is_some_and(|url| Self::proxy_urls_match(url, &proxy_url));
                Ok(Self::is_claude_live_taken_over(&config) && base_url_matches)
            }
            AppType::Codex => {
                let config = self.read_codex_live()?;
                let base_url_matches = config
                    .get("config")
                    .and_then(|value| value.as_str())
                    .is_some_and(|config_text| {
                        Self::codex_config_has_base_url_matching(config_text, |url| {
                            Self::proxy_urls_match(url, &proxy_codex_base_url)
                        })
                    });
                Ok(Self::is_codex_live_taken_over(&config) && base_url_matches)
            }
            AppType::Gemini => {
                let config = self.read_gemini_live()?;
                let base_url_matches = config
                    .get("env")
                    .and_then(|value| value.get("GOOGLE_GEMINI_BASE_URL"))
                    .and_then(|value| value.as_str())
                    .is_some_and(|url| Self::proxy_urls_match(url, &proxy_url));
                Ok(Self::is_gemini_live_taken_over(&config) && base_url_matches)
            }
            AppType::GrokBuild => {
                let config = self.read_grok_live()?;
                let base_url_matches =
                    config
                        .get("config")
                        .and_then(Value::as_str)
                        .is_some_and(|config_toml| {
                            crate::grok_config::base_url_matches(config_toml, |url| {
                                Self::proxy_urls_match(url, &proxy_grok_base_url)
                            })
                        });
                Ok(Self::is_grok_live_taken_over(&config) && base_url_matches)
            }
            _ => Ok(false),
        }
    }

    /// Called while profile apply holds the Codex switch lock.
    pub(crate) async fn can_hot_switch_codex_for_profile_apply_locked(&self) -> bool {
        let app = AppType::Codex;
        if !self.is_running().await
            || !self
                .db
                .get_proxy_config_for_app(app.as_str())
                .await
                .is_ok_and(|config| config.enabled)
            || !self
                .live_takeover_matches_current_proxy(&app)
                .await
                .unwrap_or(false)
        {
            return false;
        }

        let Ok(Some(backup)) = self.db.get_live_backup(app.as_str()).await else {
            return false;
        };
        let Ok(config) = serde_json::from_str::<Value>(&backup.original_config) else {
            return false;
        };
        config
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(|text| crate::codex_config::validate_config_toml(text).is_ok())
            && config.get("auth").is_none_or(Value::is_object)
            && !Self::live_has_proxy_placeholder_for_app(&app, &config)
    }

    /// 校验刚写入的接管配置是否真的能被客户端命中。
    ///
    /// 这里不信任 UI/DB 的“已启用”状态，而是同时检查本地代理进程和
    /// 目标应用的 live 配置。Codex Desktop 场景里，若这里通过但请求仍未
    /// 进入 15721，后续排障就可以明确落到 Desktop App 已加载会话未刷新配置。
    async fn verify_takeover_activation_after_write(
        &self,
        app_type: &AppType,
        provider_id: &str,
    ) -> Result<(), String> {
        let app_type_str = app_type.as_str();
        let (proxy_url, proxy_codex_base_url) = self.build_proxy_urls().await?;
        let proxy_running = self.is_running().await;
        let live_matches = self.live_takeover_matches_current_proxy(app_type).await?;

        log::info!(
            "takeover_activation_check app={app_type_str} provider={provider_id} proxy_running={proxy_running} expected_proxy_url={proxy_url} expected_codex_base_url={proxy_codex_base_url} live_matches_current_proxy={live_matches}"
        );

        if !proxy_running || !live_matches {
            let config_path = match app_type {
                AppType::Codex => Some(crate::codex_config::get_codex_config_path()),
                _ => None,
            };
            log::error!(
                "takeover_activation_failed app={app_type_str} provider={provider_id} proxy_running={proxy_running} live_matches_current_proxy={live_matches} config_path={}",
                config_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "<not-codex>".to_string())
            );
            let codex_route_summary = if matches!(app_type, AppType::Codex) {
                self.read_codex_live()
                    .ok()
                    .and_then(|live| {
                        live.get("config")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .and_then(|text| {
                        let has_proxy_token = crate::codex_config::extract_codex_experimental_bearer_token(&text)
                            .as_deref()
                            == Some(PROXY_TOKEN_PLACEHOLDER);
                        let raw_proxy_token = text.contains(PROXY_TOKEN_PLACEHOLDER);
                        text.parse::<toml::Value>()
                            .ok()
                            .map(|doc| (doc, has_proxy_token, raw_proxy_token))
                    })
                    .map(|(doc, has_proxy_token, raw_proxy_token)| {
                        let active = doc
                            .get("model_provider")
                            .and_then(toml::Value::as_str)
                            .unwrap_or("<none>");
                        let base_url = doc
                            .get("model_providers")
                            .and_then(|providers| providers.get(active))
                            .and_then(|provider| provider.get("base_url"))
                            .and_then(toml::Value::as_str)
                            .or_else(|| doc.get("base_url").and_then(toml::Value::as_str))
                            .unwrap_or("<none>");
                        format!(", active_provider={active}, live_base_url={base_url}, proxy_token={has_proxy_token}, raw_proxy_token={raw_proxy_token}")
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            return Err(format!(
                "{app_type_str} takeover 没有真正生效：proxy_running={proxy_running}, live_matches_current_proxy={live_matches}{codex_route_summary}"
            ));
        }

        Ok(())
    }

    fn cleanup_claude_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let mut config = self.read_claude_live()?;

        let Some(env) = config.get_mut("env").and_then(|v| v.as_object_mut()) else {
            return Ok(());
        };

        for key in [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if env.get(key).and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER) {
                env.remove(key);
            }
        }

        if env
            .get("ANTHROPIC_BASE_URL")
            .and_then(|v| v.as_str())
            .map(Self::is_local_proxy_url)
            .unwrap_or(false)
        {
            env.remove("ANTHROPIC_BASE_URL");
        }

        self.write_claude_live(&config)?;
        Ok(())
    }

    fn cleanup_codex_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let mut config = self.read_codex_live()?;

        if let Some(auth) = config.get_mut("auth").and_then(|v| v.as_object_mut()) {
            if auth.get("OPENAI_API_KEY").and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER)
            {
                auth.remove("OPENAI_API_KEY");
            }
        }

        if let Some(cfg_str) = config.get("config").and_then(|v| v.as_str()) {
            let updated = Self::remove_local_toml_base_url(cfg_str);
            let updated =
                crate::codex_config::remove_codex_experimental_bearer_token_if(&updated, |token| {
                    token == PROXY_TOKEN_PLACEHOLDER
                })
                .map_err(|e| format!("清理 Codex 接管占位符失败: {e}"))?;
            let updated = crate::codex_config::remove_codex_multirouter_proxy_route(&updated)
                .map_err(|e| format!("清理 Codex MultiRouter 接管路由失败: {e}"))?;
            let updated = crate::codex_config::remove_codex_official_proxy_route(&updated)
                .map_err(|e| format!("清理 Codex 官方接管路由失败: {e}"))?;
            config["config"] = json!(updated);
        }

        self.write_codex_live(&config)?;
        Ok(())
    }

    /// Remove local proxy base_url from TOML（委托给 codex_config 共享实现）
    fn remove_local_toml_base_url(toml_str: &str) -> String {
        crate::codex_config::remove_codex_toml_base_url_if(toml_str, Self::is_local_proxy_url)
    }

    fn cleanup_gemini_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let mut config = self.read_gemini_live()?;

        let Some(env) = config.get_mut("env").and_then(|v| v.as_object_mut()) else {
            return Ok(());
        };

        if env.get("GEMINI_API_KEY").and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER) {
            env.remove("GEMINI_API_KEY");
        }

        if env
            .get("GOOGLE_GEMINI_BASE_URL")
            .and_then(|v| v.as_str())
            .map(Self::is_local_proxy_url)
            .unwrap_or(false)
        {
            env.remove("GOOGLE_GEMINI_BASE_URL");
        }

        self.write_gemini_live(&config)?;
        Ok(())
    }

    fn cleanup_grok_takeover_placeholders_in_live(&self) -> Result<(), String> {
        let config = self.read_grok_live()?;
        let Some(config_toml) = config.get("config").and_then(Value::as_str) else {
            return Ok(());
        };
        if !crate::grok_config::has_proxy_placeholder(config_toml, PROXY_TOKEN_PLACEHOLDER) {
            return Ok(());
        }

        // A valid provider snapshot should normally restore before this fallback.
        // Clearing the token prevents a stale local route from looking usable.
        let updated = crate::grok_config::update_api_key(config_toml, "")
            .map_err(|e| format!("清理 Grok Build 接管占位符失败: {e}"))?;
        crate::config::write_text_file(&crate::grok_config::get_grok_config_path(), &updated)
            .map_err(|e| format!("写入 Grok Build 配置失败: {e}"))
    }

    /// 检查是否处于 Live 接管模式
    pub async fn is_takeover_active(&self) -> Result<bool, String> {
        let status = self.get_takeover_status().await?;
        Ok(status.claude || status.codex || status.gemini || status.grokbuild)
    }

    /// 从异常退出中恢复（启动时调用）
    ///
    /// 检测到 Live 备份残留时调用此方法。
    /// 会恢复 Live 配置、清除接管标志、删除备份。
    pub async fn recover_from_crash(&self) -> Result<(), String> {
        // 1. 恢复 Live 配置
        self.restore_live_configs_with_policy(LiveRestorePolicy::PreserveCurrentUnowned)
            .await?;

        // 2. 清除接管标志
        self.db
            .set_live_takeover_active(false)
            .await
            .map_err(|e| format!("清除接管状态失败: {e}"))?;

        // 3. 删除备份
        self.db
            .delete_all_live_backups()
            .await
            .map_err(|e| format!("删除备份失败: {e}"))?;

        log::info!("已从异常退出中恢复 Live 配置");
        Ok(())
    }

    /// 检测 Live 配置是否处于"被接管"的残留状态
    ///
    /// 用于兜底处理：当数据库备份缺失但 Live 文件已经写成代理占位符时，
    /// 启动流程可以据此触发恢复逻辑。
    pub fn detect_takeover_in_live_configs(&self) -> bool {
        if let Ok(config) = self.read_claude_live() {
            if Self::is_claude_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_codex_live() {
            if Self::is_codex_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_gemini_live() {
            if Self::is_gemini_live_taken_over(&config) {
                return true;
            }
        }

        if let Ok(config) = self.read_grok_live() {
            if Self::is_grok_live_taken_over(&config) {
                return true;
            }
        }

        false
    }

    fn is_claude_live_taken_over(config: &Value) -> bool {
        let env = match config.get("env").and_then(|v| v.as_object()) {
            Some(env) => env,
            None => return false,
        };

        for key in [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if env.get(key).and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER) {
                return true;
            }
        }

        false
    }

    fn codex_live_has_proxy_placeholder(config: &Value) -> bool {
        if config
            .get("auth")
            .and_then(|v| v.as_object())
            .and_then(|auth| auth.get("OPENAI_API_KEY"))
            .and_then(|v| v.as_str())
            == Some(PROXY_TOKEN_PLACEHOLDER)
        {
            return true;
        }

        config
            .get("config")
            .and_then(|v| v.as_str())
            .and_then(crate::codex_config::extract_codex_experimental_bearer_token)
            .as_deref()
            == Some(PROXY_TOKEN_PLACEHOLDER)
    }

    fn is_codex_live_taken_over(config: &Value) -> bool {
        Self::codex_live_has_proxy_placeholder(config)
            || config
                .get("config")
                .and_then(|v| v.as_str())
                .is_some_and(|config_text| {
                    crate::codex_config::codex_config_has_official_proxy_route(config_text)
                        || Self::codex_config_has_native_multirouter_proxy_route(config_text)
                })
    }

    fn codex_config_has_native_multirouter_proxy_route(config_text: &str) -> bool {
        let Ok(doc) = toml::from_str::<toml::Value>(config_text) else {
            return false;
        };
        let provider_id = crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID;
        if doc.get("model_provider").and_then(toml::Value::as_str) != Some(provider_id) {
            return false;
        }
        let Some(provider) = doc
            .get("model_providers")
            .and_then(|providers| providers.get(provider_id))
        else {
            return false;
        };
        let local_base_url = provider
            .get("base_url")
            .and_then(toml::Value::as_str)
            .is_some_and(Self::is_local_proxy_url);
        let router_marker = provider
            .get("http_headers")
            .and_then(|headers| headers.get("x-cc-switch-proxy-mode"))
            .and_then(toml::Value::as_str)
            == Some("router");

        local_base_url && router_marker
    }

    fn is_gemini_live_taken_over(config: &Value) -> bool {
        let env = match config.get("env").and_then(|v| v.as_object()) {
            Some(env) => env,
            None => return false,
        };
        env.get("GEMINI_API_KEY").and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER)
    }

    fn is_grok_live_taken_over(config: &Value) -> bool {
        config
            .get("config")
            .and_then(Value::as_str)
            .is_some_and(|config_toml| {
                crate::grok_config::has_proxy_placeholder(config_toml, PROXY_TOKEN_PLACEHOLDER)
            })
    }

    /// 判断给定的 Live/备份配置是否已被代理接管（包含占位符）
    ///
    /// 用途：检测"备份里存的其实是代理配置"这种异常历史状态。
    /// 如果发现，备份不可信，备份路径不能写入（否则会把代理配置固化进备份槽），
    /// 恢复路径不能读取（否则会把代理占位符原样写回 Live，永久卡在代理地址）。
    /// 两种情况下都应该走 SSOT 兜底重建 Live。
    fn live_has_proxy_placeholder_for_app(app_type: &AppType, config: &Value) -> bool {
        match app_type {
            AppType::Claude => Self::is_claude_live_taken_over(config),
            AppType::Codex => Self::is_codex_live_taken_over(config),
            AppType::Gemini => Self::is_gemini_live_taken_over(config),
            AppType::GrokBuild => Self::is_grok_live_taken_over(config),
            _ => false,
        }
    }

    /// 从供应商配置更新 Live 备份（用于代理模式下的热切换）
    ///
    /// 与 backup_live_configs() 不同，此方法从供应商的 settings_config 生成备份，
    /// 而不是从 Live 文件读取（因为 Live 文件已被代理接管）。
    pub async fn update_live_backup_from_provider(
        &self,
        app_type: &str,
        provider: &Provider,
    ) -> Result<(), String> {
        let _guard = self.switch_locks.lock_for_app(app_type).await;
        self.update_live_backup_from_provider_inner(app_type, provider)
            .await
    }

    /// 仅供已持有 per-app 切换锁的调用方使用。
    pub(crate) async fn update_live_backup_from_provider_inner(
        &self,
        app_type: &str,
        provider: &Provider,
    ) -> Result<(), String> {
        self.update_live_backup_from_provider_with_edit_after_switch_lock(app_type, provider, None)
            .await
    }

    pub(crate) async fn update_live_backup_from_provider_with_edit_after_switch_lock(
        &self,
        app_type: &str,
        provider: &Provider,
        edit: Option<&CodexCommonConfigEdit>,
    ) -> Result<(), String> {
        let app_type_enum = parse_local_proxy_app(app_type)?;
        let mut effective_settings =
            build_effective_settings_with_common_config(self.db.as_ref(), &app_type_enum, provider)
                .map_err(|e| format!("构建 {app_type} 有效配置失败: {e}"))?;

        if matches!(app_type_enum, AppType::Codex) {
            let existing_backup_value = self
                .db
                .get_live_backup(app_type)
                .await
                .map_err(|e| format!("读取 {app_type} 现有备份失败: {e}"))?
                .map(|backup| {
                    serde_json::from_str::<Value>(&backup.original_config)
                        .map_err(|e| format!("解析 {app_type} 现有备份失败: {e}"))
                })
                .transpose()?;
            // A stale takeover marker can survive without its DB backup (for
            // example after a partial cleanup). In that abnormal state the live
            // auth file is still the only copy of the user's login, so use it as
            // the preservation source instead of replacing it with the empty
            // official seed snapshot.
            let existing_backup_value = match existing_backup_value {
                Some(backup) => Some(backup),
                None if edit.is_some() => match crate::codex_config::read_codex_live_settings() {
                    Ok(live) => Some(live),
                    Err(crate::error::AppError::Localized {
                        key: "codex.live.missing",
                        ..
                    }) => None,
                    Err(error) => return Err(format!("读取 Codex Live 配置失败: {error}")),
                },
                None => self.read_codex_live().ok(),
            };

            if let Some(existing_value) = existing_backup_value.as_ref() {
                Self::preserve_codex_user_config_from_existing_config(
                    &mut effective_settings,
                    existing_value,
                    provider,
                )?;
                Self::preserve_codex_auth_in_backup(
                    &mut effective_settings,
                    existing_value,
                    crate::proxy::providers::is_codex_official_provider(provider),
                )?;
            }

            // 统一会话开关：备份是接管释放时恢复 live 的来源，官方配置的
            // 共享 custom 路由注入必须落在备份里，否则恢复后开关失效。
            crate::codex_config::apply_codex_unified_session_bucket_to_settings(
                provider.category.as_deref(),
                &mut effective_settings,
            )
            .map_err(|e| format!("注入统一会话路由失败: {e}"))?;
            if let Some(edit) = edit {
                let config = effective_settings["config"].as_str().unwrap_or("");
                let edited = edit
                    .apply_without_mcp(config)
                    .map_err(|error| error.to_string())?;
                effective_settings["config"] = json!(edited);
            }
        }

        if matches!(app_type_enum, AppType::GrokBuild) {
            let existing_value = self
                .db
                .get_live_backup(app_type)
                .await
                .map_err(|e| format!("读取 {app_type} 现有备份失败: {e}"))?
                .map(|backup| {
                    serde_json::from_str::<Value>(&backup.original_config)
                        .map_err(|e| format!("解析 {app_type} 现有备份失败: {e}"))
                })
                .transpose()?
                .or_else(|| self.read_grok_live().ok());
            if let Some(existing_value) = existing_value.as_ref() {
                Self::preserve_toml_mcp_servers_from_existing_config(
                    &mut effective_settings,
                    existing_value,
                )?;
            }
        }

        let backup_json = match app_type_enum {
            AppType::Claude => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Claude 配置失败: {e}"))?,
            AppType::Codex => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Codex 配置失败: {e}"))?,
            AppType::GrokBuild => serde_json::to_string(&effective_settings)
                .map_err(|e| format!("序列化 Grok Build 配置失败: {e}"))?,
            AppType::Gemini => {
                // Gemini takeover 仅修改 .env；settings.json（含 mcpServers）保持原样。
                let env_backup = if let Some(env) = effective_settings.get("env") {
                    json!({ "env": env })
                } else {
                    json!({ "env": {} })
                };
                serde_json::to_string(&env_backup)
                    .map_err(|e| format!("序列化 Gemini 配置失败: {e}"))?
            }
            _ => return Err(format!("未知的应用类型: {app_type}")),
        };

        self.db
            .save_live_backup(app_type, &backup_json)
            .await
            .map_err(|e| format!("更新 {app_type} 备份失败: {e}"))?;

        log::info!("已更新 {app_type} Live 备份（热切换）");
        Ok(())
    }

    pub async fn hot_switch_provider(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<HotSwitchOutcome, String> {
        let _guard = self.switch_locks.lock_for_app(app_type).await;
        self.hot_switch_provider_inner(app_type, provider_id).await
    }

    pub(crate) async fn hot_switch_provider_inner(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<HotSwitchOutcome, String> {
        self.hot_switch_provider_with_policy(app_type, provider_id, None, false)
            .await
            .map(|(outcome, _)| outcome)
    }

    pub(crate) async fn hot_switch_provider_capturing_activation(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<Option<ActivationProjection>, String> {
        self.hot_switch_provider_with_policy(app_type, provider_id, None, true)
            .await
            .map(|(_, projection)| projection)
    }

    pub(crate) async fn hot_switch_failover_provider_after_switch_lock(
        &self,
        app_type: &str,
        provider_id: &str,
        reason: AutomaticSwitchReason,
    ) -> Result<HotSwitchOutcome, String> {
        self.hot_switch_provider_with_policy(app_type, provider_id, Some(reason), false)
            .await
            .map(|(outcome, _)| outcome)
    }

    async fn hot_switch_provider_with_policy(
        &self,
        app_type: &str,
        provider_id: &str,
        automatic_reason: Option<AutomaticSwitchReason>,
        capture_activation: bool,
    ) -> Result<(HotSwitchOutcome, Option<ActivationProjection>), String> {
        let app_type_enum = parse_local_proxy_app(app_type)?;
        let provider = self
            .db
            .get_provider_by_id(provider_id, app_type)
            .map_err(|e| format!("读取供应商失败: {e}"))?;
        let provider = match provider {
            Some(provider) => provider,
            None if automatic_reason.is_some() => return Ok((HotSwitchOutcome::default(), None)),
            None => return Err(format!("供应商不存在: {provider_id}")),
        };
        if automatic_reason.is_some() && !provider.in_failover_queue {
            return Ok((HotSwitchOutcome::default(), None));
        }

        // Defense-in-depth: only the built-in Codex official provider supports
        // native OpenAI auth passthrough during takeover.
        if provider.category.as_deref() == Some("official")
            && !crate::services::provider::official_provider_supports_proxy_takeover(
                &app_type_enum,
                &provider,
            )
        {
            return Err(
                "代理接管模式下不能切换到官方供应商 (Cannot switch to official provider during proxy takeover)"
                    .to_string(),
            );
        }

        let previous_provider_id =
            crate::settings::get_effective_current_provider(&self.db, &app_type_enum)
                .map_err(|e| format!("读取当前供应商失败: {e}"))?;
        let logical_target_changed = previous_provider_id.as_deref() != Some(provider_id);
        if automatic_reason.is_some() && !logical_target_changed {
            return Ok((HotSwitchOutcome::default(), None));
        }
        if matches!(automatic_reason, Some(AutomaticSwitchReason::Recovery)) {
            let queue = self
                .db
                .get_failover_queue(app_type)
                .map_err(|error| error.to_string())?;
            let queue_priority = |id: &str| {
                queue
                    .iter()
                    .find(|item| item.provider_id == id)
                    .and_then(|item| item.sort_index)
            };
            let recovered_order = queue_priority(provider_id);
            let current_order = previous_provider_id.as_deref().and_then(queue_priority);
            let higher_priority = matches!(
                (recovered_order, current_order),
                (Some(recovered), Some(current)) if recovered < current
            );
            if !higher_priority {
                return Ok((HotSwitchOutcome::default(), None));
            }
        }
        let previous_local_provider_id = crate::settings::get_current_provider(&app_type_enum);

        let has_backup = self
            .db
            .get_live_backup(app_type_enum.as_str())
            .await
            .map_err(|e| format!("读取 {app_type} 备份失败: {e}"))?
            .is_some();
        let live_taken_over = self.detect_takeover_in_live_config_for_app(&app_type_enum);
        let should_sync_backup = has_backup || live_taken_over;

        // All fallible backup/live writes must finish before committing the logical
        // current provider. Otherwise a failed hot switch leaves the UI pointing at
        // the new provider while the proxy still serves the old one (and the next
        // query may fall back to the first provider).
        let previous_backup = if should_sync_backup {
            self.db
                .get_live_backup(app_type_enum.as_str())
                .await
                .map_err(|e| format!("读取 {app_type} 原备份失败: {e}"))?
        } else {
            None
        };
        let previous_live_before_direct_write = if has_backup
            && !live_taken_over
            && matches!(app_type_enum, AppType::Codex)
        {
            Some(
                self.read_codex_live()
                    .and_then(|config| Self::capture_live_backup_catalog(&AppType::Codex, config))
                    .map_err(|error| format!("读取 Codex 原 Live 配置失败: {error}"))?,
            )
        } else {
            None
        };

        let prepare_result: Result<Option<ActivationProjection>, String> = async {
            if should_sync_backup {
                self.update_live_backup_from_provider_inner(app_type, &provider)
                    .await?;

                if matches!(app_type_enum, AppType::Claude) {
                    self.sync_claude_live_from_provider_while_proxy_active(&provider)
                        .await?;
                } else if live_taken_over && matches!(app_type_enum, AppType::Codex) {
                    return self
                        .sync_codex_live_from_provider_while_proxy_active_inner(
                            &provider,
                            capture_activation,
                            None,
                        )
                        .await;
                } else if live_taken_over && matches!(app_type_enum, AppType::GrokBuild) {
                    self.sync_grok_live_from_provider_while_proxy_active(&provider)
                        .await?;
                }
            }

            if has_backup && !live_taken_over && matches!(app_type_enum, AppType::Codex) {
                let mut effective_settings = build_effective_settings_with_common_config(
                    self.db.as_ref(),
                    &AppType::Codex,
                    &provider,
                )
                .map_err(|e| format!("构建 Codex 有效配置失败: {e}"))?;
                let (projected_provider, projection_artifact) =
                    self.codex_provider_with_projected_model_catalog(Some(&provider))?;
                if let Some(artifact) = projection_artifact.as_ref() {
                    crate::codex_multirouter::projection::apply_projection_owned_settings(
                        &mut effective_settings,
                        &artifact.projection_settings,
                    );
                } else if let Some(projected) = projected_provider.as_ref() {
                    if let Some(model_catalog) =
                        crate::codex_multirouter::catalog::read_catalog(&projected.settings_config)
                            .cloned()
                    {
                        effective_settings["modelCatalog"] = model_catalog;
                    }
                }
                let auth = effective_settings
                    .get("auth")
                    .ok_or_else(|| "Codex 供应商缺少 auth 配置".to_string())?;
                let config_str = effective_settings.get("config").and_then(|v| v.as_str());
                let profile =
                    crate::proxy::providers::resolve_codex_catalog_tool_profile(&provider);

                let provider_context =
                    crate::codex_config::codex_provider_classification_context(self.db.as_ref())
                        .map_err(|e| format!("读取 Codex Provider 分类上下文失败: {e}"))?;
                if let Some(artifact) = projection_artifact.as_ref() {
                    crate::codex_config::write_codex_provider_live_with_catalog_and_provider_context_and_projection_artifact(
                        &effective_settings,
                        provider.category.as_deref(),
                        auth,
                        config_str,
                        profile,
                        &provider_context,
                        Some(&provider),
                        artifact,
                    )
                } else {
                    crate::codex_config::write_codex_provider_live_with_catalog_and_provider_context(
                        &effective_settings,
                        provider.category.as_deref(),
                        auth,
                        config_str,
                        profile,
                        &provider_context,
                        Some(&provider),
                    )
                }
                .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
            }

            Ok(None)
        }
        .await;

        let written_projection = match prepare_result {
            Ok(projection) => projection,
            Err(error) => {
                self.rollback_hot_switch_preparation(
                    &app_type_enum,
                    previous_backup.as_ref(),
                    previous_provider_id.as_deref(),
                    should_sync_backup,
                    live_taken_over,
                    previous_live_before_direct_write.as_ref(),
                )
                .await;
                return Err(error);
            }
        };

        if let Err(error) = crate::settings::set_current_provider(&app_type_enum, Some(provider_id))
        {
            self.rollback_hot_switch_preparation(
                &app_type_enum,
                previous_backup.as_ref(),
                previous_provider_id.as_deref(),
                should_sync_backup,
                live_taken_over,
                previous_live_before_direct_write.as_ref(),
            )
            .await;
            return Err(format!("更新本地当前供应商失败: {error}"));
        }
        let prepared_revision = written_projection
            .as_ref()
            .and_then(ActivationProjection::provider_revision);
        let selection = self.commit_hot_switch_provider(app_type, provider_id, prepared_revision);
        let selection_revision = match selection {
            Ok(revision) => revision,
            Err(error) => {
                if let Err(rollback_error) = crate::settings::set_current_provider(
                    &app_type_enum,
                    previous_local_provider_id.as_deref(),
                ) {
                    log::error!("数据库切换失败后恢复本地当前供应商失败: {rollback_error}");
                }
                self.rollback_hot_switch_preparation(
                    &app_type_enum,
                    previous_backup.as_ref(),
                    previous_provider_id.as_deref(),
                    should_sync_backup,
                    live_taken_over,
                    previous_live_before_direct_write.as_ref(),
                )
                .await;
                return Err(format!("更新当前供应商失败: {error}"));
            }
        };

        if let Some(server) = self.server.read().await.as_ref() {
            server
                .set_active_target(app_type_enum.as_str(), &provider.id, &provider.name)
                .await;
        }

        let written_projection = written_projection
            .zip(selection_revision)
            .map(|(projection, revision)| projection.after_provider_selection(revision));
        Ok((
            HotSwitchOutcome {
                logical_target_changed,
            },
            written_projection,
        ))
    }

    fn commit_hot_switch_provider(
        &self,
        app_type: &str,
        provider_id: &str,
        prepared_revision: Option<crate::database::ProviderRevision>,
    ) -> Result<Option<crate::database::ProviderRevision>, crate::error::AppError> {
        if let Some(prepared) = prepared_revision {
            if let crate::database::CurrentProviderSelection::Committed(receipt) = self
                .db
                .set_current_provider_with_revision(app_type, provider_id, Some(prepared))?
            {
                return Ok(receipt);
            }
        }
        self.db.set_current_provider(app_type, provider_id)?;
        Ok(None)
    }

    #[cfg(test)]
    async fn lock_switch_for_test(&self, app_type: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.switch_locks.lock_for_app(app_type).await
    }

    /// 在 Codex provider/route 热切换时保留用户自己维护的 config.toml 配置。
    ///
    /// 目标 provider 只应该覆盖模型、model_provider、代理地址和当前 provider 表；
    /// approval_policy、sandbox_mode、workspace_write、projects、MCP 等 Codex
    /// 运行配置必须从现有 live/backup 继承，否则切一次 route 就会把 Codex 设置页的
    /// 用户选择冲掉。
    fn preserve_codex_user_config_from_existing_config(
        target_settings: &mut Value,
        existing_config: &Value,
        provider: &Provider,
    ) -> Result<(), String> {
        let target_obj = target_settings
            .as_object_mut()
            .ok_or_else(|| "TOML 应用备份必须是 JSON 对象".to_string())?;

        let target_config = target_obj
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let existing_config_text = existing_config
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let merged = Self::merge_codex_provider_config_for_takeover(
            existing_config_text,
            target_config,
            provider,
        )?;
        target_obj.insert("config".to_string(), json!(merged));
        Ok(())
    }

    fn merge_codex_provider_config_for_takeover(
        existing_config: &str,
        provider_config: &str,
        provider: &Provider,
    ) -> Result<String, String> {
        if provider_config.trim().is_empty()
            && crate::proxy::providers::is_codex_official_provider(provider)
        {
            crate::codex_config::merge_codex_proxy_switch_to_default_official_config(
                existing_config,
            )
            .map_err(|error| error.to_string())
        } else {
            Self::merge_codex_user_config_with_provider_config(existing_config, provider_config)
        }
        .map_err(|error| format!("合并 Codex 用户配置失败: {error}"))
    }

    fn merge_codex_user_config_with_provider_config(
        existing_config_text: &str,
        target_config_text: &str,
    ) -> Result<String, String> {
        crate::codex_config::merge_codex_proxy_switch_config(
            existing_config_text,
            target_config_text,
        )
        .map_err(|error| error.to_string())
    }

    /// Grok Build takeover only owns routing fields, so preserve MCP entries
    /// from the existing live config without importing unrelated settings.
    fn preserve_toml_mcp_servers_from_existing_config(
        target_settings: &mut Value,
        existing_config: &Value,
    ) -> Result<(), String> {
        let target_obj = target_settings
            .as_object_mut()
            .ok_or_else(|| "TOML 应用备份必须是 JSON 对象".to_string())?;

        let target_config = target_obj
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut target_doc = if target_config.trim().is_empty() {
            DocumentMut::new()
        } else {
            target_config
                .parse::<DocumentMut>()
                .map_err(|e| format!("解析新的 config.toml 失败: {e}"))?
        };

        let existing_config = existing_config
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if existing_config.trim().is_empty() {
            target_obj.insert("config".to_string(), json!(target_doc.to_string()));
            return Ok(());
        }

        let existing_doc = existing_config
            .parse::<DocumentMut>()
            .map_err(|e| format!("解析现有 config.toml 备份失败: {e}"))?;

        if let Some(existing_mcp_servers) = existing_doc.get("mcp_servers") {
            match target_doc.get_mut("mcp_servers") {
                Some(target_mcp_servers) => {
                    if let (Some(target_table), Some(existing_table)) = (
                        target_mcp_servers.as_table_like_mut(),
                        existing_mcp_servers.as_table_like(),
                    ) {
                        for (server_id, server_item) in existing_table.iter() {
                            if target_table.get(server_id).is_none() {
                                target_table.insert(server_id, server_item.clone());
                            }
                        }
                    } else {
                        log::warn!(
                            "config.toml contains a non-table mcp_servers section; skipping MCP merge"
                        );
                    }
                }
                None => {
                    target_doc["mcp_servers"] = existing_mcp_servers.clone();
                }
            }
        }

        target_obj.insert("config".to_string(), json!(target_doc.to_string()));
        Ok(())
    }

    fn preserve_codex_auth_in_backup(
        target_settings: &mut Value,
        existing_backup: &Value,
        preserve_api_key: bool,
    ) -> Result<(), String> {
        let Some(existing_auth) = existing_backup
            .get("auth")
            .filter(|auth| {
                !Self::codex_auth_has_proxy_placeholder(auth)
                    && (crate::codex_config::codex_auth_has_oauth_login_material(auth)
                        || (preserve_api_key
                            && crate::codex_config::codex_auth_has_login_material(auth)))
            })
            .cloned()
        else {
            return Ok(());
        };

        let Some(target_obj) = target_settings.as_object_mut() else {
            return Ok(());
        };

        let provider_auth = target_obj.get("auth").cloned().unwrap_or_else(|| json!({}));
        if let Some(config_text) = target_obj.get("config").and_then(|value| value.as_str()) {
            let live_config = crate::codex_config::prepare_codex_provider_live_config(
                &provider_auth,
                config_text,
            )
            .map_err(|e| format!("更新 Codex 备份配置失败: {e}"))?;
            target_obj.insert("config".to_string(), json!(live_config));
        }
        target_obj.insert("auth".to_string(), existing_auth);

        Ok(())
    }

    /// 代理模式下切换供应商（热切换，并按需刷新代理安全的 Live 显示字段）
    pub async fn switch_proxy_target(
        &self,
        app_type: &str,
        provider_id: &str,
    ) -> Result<(), String> {
        let outcome = self.hot_switch_provider(app_type, provider_id).await?;

        if outcome.logical_target_changed {
            log::info!("代理模式：已切换 {app_type} 的目标供应商为 {provider_id}");
        } else {
            log::debug!("代理模式：{app_type} 已对齐到目标供应商 {provider_id}");
        }
        Ok(())
    }

    /// 账号池策略保存后，按新策略重建当前接管中的 Codex 认证门面。
    ///
    /// 同时处理独立 OpenAI Official 和引用它的 MultiRouter；不启动代理、不改
    /// `auth.json`、不结束 Codex 进程。门面变化由调用方提示用户重启 Codex。
    pub fn reproject_current_codex_auth_facade_for_pool_policy(
        &self,
        pool_policy: &crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy,
    ) -> Result<CodexAuthFacadeReprojectionOutcome, String> {
        let Some(provider) = self.get_current_provider_for_app(&AppType::Codex)? else {
            return Ok(CodexAuthFacadeReprojectionOutcome::default());
        };
        self.reproject_current_codex_auth_facade_with_policy(&provider, Some(pool_policy), true)
    }

    /// Rebuild direct and legacy takeover authentication when the canonical
    /// OpenAI Official Provider changes. V2 finalizes this with the catalog.
    pub fn reproject_current_codex_auth_facade_for_provider_change(
        &self,
    ) -> Result<CodexAuthFacadeReprojectionOutcome, String> {
        let Some(provider) = self.get_current_provider_for_app(&AppType::Codex)? else {
            return Ok(CodexAuthFacadeReprojectionOutcome::default());
        };
        if crate::services::provider::ProviderService::is_codex_schema_v2_router(
            &AppType::Codex,
            &provider,
        ) {
            return Ok(CodexAuthFacadeReprojectionOutcome::default());
        }
        let pool_policy =
            crate::proxy::providers::codex_oauth_auth::read_persisted_account_pool_policy(
                &crate::config::get_app_config_dir(),
            )
            .map_err(|error| format!("读取 Codex OAuth 账号池策略失败: {error}"))?;
        self.reproject_current_codex_auth_facade_with_policy(&provider, pool_policy.as_ref(), false)
    }

    /// Plan the authentication portion of an active schema-v2 Router's live
    /// projection. Recheck the live ownership markers on each config retry.
    pub(crate) fn plan_codex_v2_takeover_auth_config(
        db: &Database,
        artifact: &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
        live_config: &str,
        providers_by_id: &HashMap<String, Provider>,
    ) -> Result<Option<String>, crate::error::AppError> {
        use crate::error::AppError;
        use crate::proxy::providers::CodexMultiRouterAuthFacade;

        let router_provider_id = &artifact.router_provider_id;
        if !artifact.compiled.routes.iter().any(|route| {
            route.enabled && route.target_provider_id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
        }) {
            return Ok(None);
        }
        let provider_id = crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID;
        let mut document = live_config.parse::<DocumentMut>().map_err(|error| {
            AppError::Config(format!("解析当前 Codex config.toml 失败: {error}"))
        })?;
        if document.get("model_provider").and_then(Item::as_str) != Some(provider_id) {
            return Ok(None);
        }
        let Some(live_provider) = document
            .get("model_providers")
            .and_then(|providers| providers.get(provider_id))
        else {
            return Ok(None);
        };
        let local_base_url = live_provider
            .get("base_url")
            .and_then(Item::as_str)
            .and_then(|url| url::Url::parse(url).ok())
            .is_some_and(|url| {
                url.scheme() == "http"
                    && url.host_str().is_some_and(|host| {
                        crate::proxy::listener_address::takeover_listen_ip(host).is_ok()
                    })
            });
        if !local_base_url {
            return Ok(None);
        }
        let bearer_token = live_provider
            .get("experimental_bearer_token")
            .and_then(Item::as_str);
        let has_router_marker = live_provider
            .get("http_headers")
            .and_then(|headers| headers.get("x-cc-switch-proxy-mode"))
            .and_then(Item::as_str)
            == Some("router");
        if bearer_token != Some(PROXY_TOKEN_PLACEHOLDER) && !has_router_marker {
            return Ok(None);
        }
        if crate::codex_multirouter::active_codex_router_id(db)?.as_ref()
            != Some(router_provider_id)
        {
            return Ok(None);
        }

        let provider = providers_by_id
            .get(router_provider_id)
            .ok_or_else(|| AppError::Config("当前 Codex Router 认证上下文不可用".to_string()))?;
        let pool_policy = if Self::codex_provider_uses_account_pool(provider, Some(providers_by_id))
        {
            crate::proxy::providers::codex_oauth_auth::read_persisted_account_pool_policy(
                &crate::config::get_app_config_dir(),
            )
            .map_err(|error| {
                AppError::Config(format!("读取 Codex OAuth 账号池策略失败: {error}"))
            })?
        } else {
            None
        };
        let target = crate::proxy::providers::classify_codex_provider_auth_facade(
            provider,
            Some(providers_by_id),
            pool_policy.as_ref(),
        );
        let (expected_marker, expected_bearer) = match target {
            CodexMultiRouterAuthFacade::NativeMixed => (Some("router"), None),
            CodexMultiRouterAuthFacade::FullyManaged => (None, Some(PROXY_TOKEN_PLACEHOLDER)),
            CodexMultiRouterAuthFacade::LegacyPreserved => return Ok(None),
        };
        let matches_target = |provider: &Item| {
            let requires_openai_auth =
                provider.get("requires_openai_auth").and_then(Item::as_bool) == Some(true);
            let bearer = provider
                .get("experimental_bearer_token")
                .and_then(Item::as_str);
            let marker = provider
                .get("http_headers")
                .and_then(|headers| headers.get("x-cc-switch-proxy-mode"))
                .and_then(Item::as_str);
            requires_openai_auth && marker == expected_marker && bearer == expected_bearer
        };
        let can_install_alias = document["model_providers"].is_table() && live_provider.is_table();
        let alias_matches = document["model_providers"]
            .get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
            .is_some_and(|alias| {
                !crate::codex_config::codex_provider_table_has_custom_history_alias_marker(alias)
                    || matches_target(alias)
            });
        if matches_target(live_provider) && (!can_install_alias || alias_matches) {
            return Ok(None);
        }
        Self::apply_codex_multirouter_auth_facade_to_doc(&mut document, provider_id, target);
        if let Some(providers) = document["model_providers"]
            .as_table_mut()
            .filter(|_| can_install_alias)
        {
            crate::codex_config::install_codex_custom_history_proxy_alias(providers, provider_id)?;
        }
        Ok(Some(document.to_string()))
    }

    fn reproject_current_codex_auth_facade_with_policy(
        &self,
        provider: &Provider,
        pool_policy: Option<&crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy>,
        only_if_account_pool: bool,
    ) -> Result<CodexAuthFacadeReprojectionOutcome, String> {
        let providers_by_id = self
            .db
            .get_all_providers(AppType::Codex.as_str())
            .map_err(|error| format!("读取 Codex Provider 认证上下文失败: {error}"))?
            .into_iter()
            .collect::<HashMap<_, _>>();
        if only_if_account_pool
            && !Self::codex_provider_uses_account_pool(provider, Some(&providers_by_id))
        {
            return Ok(CodexAuthFacadeReprojectionOutcome::default());
        }

        let target = crate::proxy::providers::classify_codex_provider_auth_facade(
            provider,
            Some(&providers_by_id),
            pool_policy,
        );
        let facade = match target {
            crate::proxy::providers::CodexMultiRouterAuthFacade::NativeMixed => {
                Some("native_mixed".to_string())
            }
            crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged => {
                Some("fully_managed".to_string())
            }
            crate::proxy::providers::CodexMultiRouterAuthFacade::LegacyPreserved => None,
        };
        if !self.detect_takeover_in_live_config_for_app(&AppType::Codex) || facade.is_none() {
            return Ok(CodexAuthFacadeReprojectionOutcome {
                facade,
                ..Default::default()
            });
        }

        let mut live = self.read_codex_live()?;
        let config_text = live.get("config").and_then(Value::as_str).unwrap_or("");
        let current_doc = config_text
            .parse::<DocumentMut>()
            .map_err(|error| format!("解析当前 Codex config.toml 失败: {error}"))?;
        let is_multirouter = Self::codex_provider_has_enabled_routing(Some(provider));
        let provider_id = if is_multirouter {
            crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID
        } else if crate::settings::unify_codex_session_history() {
            crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID
        } else {
            "openai"
        };
        let current = Self::legacy_codex_multirouter_auth_facade(&current_doc, provider_id);
        let base_url = crate::codex_config::extract_codex_base_url(config_text)
            .ok_or_else(|| "当前 Codex 接管配置缺少本地 base_url".to_string())?;
        let updated = Self::apply_codex_proxy_toml_config_with_pool_policy_and_system_proxy_policy(
            config_text,
            &base_url,
            Some(provider),
            Some(&providers_by_id),
            pool_policy,
            self.codex_respect_system_proxy_enabled(),
        )?;
        let mut updated_doc = updated
            .parse::<DocumentMut>()
            .map_err(|error| format!("解析重投影后的 Codex config.toml 失败: {error}"))?;
        if is_multirouter {
            Self::apply_codex_multirouter_auth_facade_to_doc(&mut updated_doc, provider_id, target);
        } else if crate::settings::unify_codex_session_history() {
            Self::apply_codex_auth_facade_to_doc(&mut updated_doc, provider_id, target, None);
        }
        live["config"] = json!(updated_doc.to_string());
        self.write_codex_takeover_live_for_provider(&live, Some(provider))?;

        let facade_changed = current != target;
        if facade_changed {
            log::info!(
                "Codex 认证门面已随账号池策略变化: {:?} -> {:?}; 需要重启 Codex",
                current,
                target
            );
        }
        Ok(CodexAuthFacadeReprojectionOutcome {
            applied: true,
            facade_changed,
            codex_restart_required: facade_changed,
            facade,
        })
    }

    // ==================== Live 配置读写辅助方法 ====================

    fn codex_providers_by_id(&self) -> Result<HashMap<String, Provider>, String> {
        self.db
            .get_all_providers(AppType::Codex.as_str())
            .map(|providers| providers.into_iter().collect())
            .map_err(|error| format!("读取 Codex Provider 认证上下文失败: {error}"))
    }

    fn codex_respect_system_proxy_enabled(&self) -> bool {
        self.db.get_codex_respect_system_proxy().unwrap_or(false)
    }

    /// Apply the user-selected Codex system-proxy policy immediately when the
    /// local Codex config is already owned by takeover.
    /// The caller holds the Codex switch lock across the database update.
    pub(crate) fn sync_codex_system_proxy_policy_while_takeover_active(
        &self,
    ) -> Result<(), String> {
        use crate::codex_config::{self, get_codex_auth_path};

        if !self.detect_takeover_in_live_config_for_app(&AppType::Codex) {
            return Ok(());
        }
        let enabled = self.codex_respect_system_proxy_enabled();
        let auth_path = get_codex_auth_path();
        codex_config::reconcile_codex_live_config_if(|config_text| {
            let auth = if auth_path.exists() {
                let Ok(auth) = read_json_file::<Value>(&auth_path) else {
                    return Ok(None);
                };
                auth
            } else {
                Value::Null
            };
            if !Self::is_codex_live_taken_over(&json!({"auth": auth, "config": config_text})) {
                return Ok(None);
            }
            let mut doc = config_text.parse::<DocumentMut>().map_err(|error| {
                crate::error::AppError::Config(format!("解析 Codex Live config.toml 失败: {error}"))
            })?;
            codex_config::set_codex_respect_system_proxy(&mut doc, enabled)?;
            let updated = doc.to_string();
            Ok((updated != config_text).then_some(updated))
        })
        .map(|_| ())
        .map_err(|error| format!("更新 Codex 系统代理策略失败: {error}"))
    }

    /// 更新 TOML 字符串中的 base_url（委托给 codex_config 共享实现）
    #[cfg(test)]
    fn update_toml_base_url(toml_str: &str, new_url: &str) -> String {
        crate::codex_config::update_codex_toml_field(toml_str, "base_url", new_url)
            .unwrap_or_else(|_| toml_str.to_string())
    }

    /// 接管 Codex 时，把官方客户端指向一个本地自定义 Responses provider。
    ///
    /// 这里不能使用内置 `openai` provider：官方 Codex 会把它视为保留供应商，
    /// 并继承 OpenAI/ChatGPT 专用的登录、WebSocket 和 attestation 能力。多路由的
    /// 正确边界是：Codex 只看到一个本地 Responses 入口，真实上游 provider、
    /// API 格式和转换层都由 CC Switch 后端路由规则决定。
    #[cfg(test)]
    fn apply_codex_proxy_toml_config_for_provider(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
    ) -> Result<String, String> {
        Self::apply_codex_proxy_toml_config_for_provider_with_system_proxy_policy(
            toml_str, proxy_url, provider, true,
        )
    }

    #[cfg(test)]
    fn apply_codex_proxy_toml_config_for_provider_with_system_proxy_policy(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
        respect_system_proxy: bool,
    ) -> Result<String, String> {
        Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
            toml_str,
            proxy_url,
            provider,
            None,
            None,
            respect_system_proxy,
        )
    }

    fn apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
        providers_by_id: Option<&HashMap<String, Provider>>,
        explicit_pool_policy: Option<
            &crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy,
        >,
        respect_system_proxy: bool,
    ) -> Result<String, String> {
        let persisted_pool_policy = if explicit_pool_policy.is_none()
            && provider.is_some_and(|provider| {
                Self::codex_provider_uses_account_pool(provider, providers_by_id)
            }) {
            match crate::proxy::providers::codex_oauth_auth::read_persisted_account_pool_policy(
                &crate::config::get_app_config_dir(),
            ) {
                Ok(policy) => policy,
                Err(error) => {
                    log::warn!("读取 Codex OAuth 账号池策略失败，保留旧 Router 认证门面: {error}");
                    None
                }
            }
        } else {
            None
        };
        let pool_policy = explicit_pool_policy.or(persisted_pool_policy.as_ref());
        Self::apply_codex_proxy_toml_config_with_pool_policy_and_system_proxy_policy(
            toml_str,
            proxy_url,
            provider,
            providers_by_id,
            pool_policy,
            respect_system_proxy,
        )
    }

    #[cfg(test)]
    fn apply_codex_proxy_toml_config_with_provider_context(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
        providers_by_id: Option<&HashMap<String, Provider>>,
        pool_policy: Option<&crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy>,
    ) -> Result<String, String> {
        Self::apply_codex_proxy_toml_config_with_context_and_system_proxy_policy(
            toml_str,
            proxy_url,
            provider,
            providers_by_id,
            pool_policy,
            true,
        )
    }

    #[cfg(test)]
    fn apply_codex_proxy_toml_config_with_pool_policy(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
        pool_policy: Option<&crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy>,
    ) -> Result<String, String> {
        Self::apply_codex_proxy_toml_config_with_pool_policy_and_system_proxy_policy(
            toml_str,
            proxy_url,
            provider,
            None,
            pool_policy,
            true,
        )
    }

    fn apply_codex_proxy_toml_config_with_pool_policy_and_system_proxy_policy(
        toml_str: &str,
        proxy_url: &str,
        provider: Option<&Provider>,
        providers_by_id: Option<&HashMap<String, Provider>>,
        pool_policy: Option<&crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy>,
        respect_system_proxy: bool,
    ) -> Result<String, String> {
        if provider.is_some_and(crate::proxy::providers::is_codex_official_provider) {
            let provider = provider.expect("checked provider");
            let projected =
                crate::codex_config::apply_codex_official_proxy_route_with_system_proxy_policy(
                    toml_str,
                    proxy_url,
                    respect_system_proxy,
                )
                .map_err(|error| format!("生成 Codex 官方接管配置失败: {error}"))?;
            let mut doc = projected
                .parse::<DocumentMut>()
                .map_err(|error| format!("解析 Codex 官方接管配置失败: {error}"))?;
            let classified = crate::proxy::providers::classify_codex_provider_auth_facade(
                provider,
                providers_by_id,
                pool_policy,
            );
            // Native official login can stay on built-in `openai` when unified
            // history is disabled. Managed OAuth still needs a named route so
            // the proxy-owned bearer placeholder remains the auth source.
            let use_custom_route = crate::settings::unify_codex_session_history()
                || matches!(
                    classified,
                    crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged
                );
            if use_custom_route {
                doc["model_provider"] =
                    toml_edit::value(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID);
                let mut providers = doc
                    .as_table_mut()
                    .remove("model_providers")
                    .and_then(|item| item.into_table().ok())
                    .unwrap_or_else(toml_edit::Table::new);
                providers.insert(
                    crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
                    toml_edit::Item::Table(crate::codex_config::codex_official_provider_table(
                        Some(proxy_url),
                        false,
                    )),
                );
                doc["model_providers"] = toml_edit::Item::Table(providers);
                let facade = match classified {
                    crate::proxy::providers::CodexMultiRouterAuthFacade::LegacyPreserved => {
                        let previous = toml_str.parse::<DocumentMut>().ok();
                        previous
                            .as_ref()
                            .map(|doc| {
                                Self::legacy_codex_multirouter_auth_facade(
                                    doc,
                                    crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
                                )
                            })
                            .unwrap_or(
                                crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged,
                            )
                    }
                    facade => facade,
                };
                Self::apply_codex_auth_facade_to_doc(
                    &mut doc,
                    crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID,
                    facade,
                    None,
                );
            }
            return Ok(doc.to_string());
        }

        let mut doc = toml_str
            .parse::<DocumentMut>()
            .map_err(|error| format!("解析 Codex config.toml 失败: {error}"))?;

        let is_multirouter = Self::codex_provider_has_enabled_routing(provider);
        let proxy_provider_id = if is_multirouter {
            crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID
        } else {
            crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID
        };
        let legacy_facade = is_multirouter
            .then(|| Self::legacy_codex_multirouter_auth_facade(&doc, proxy_provider_id));
        let proxy_provider_name = if provider
            .is_some_and(crate::proxy::providers::codex_provider_remote_compaction_enabled)
        {
            "OpenAI"
        } else {
            provider
                .map(|provider| provider.name.as_str())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(CODEX_LOCAL_PROXY_PROVIDER_NAME)
        };
        let remote_compaction_capability =
            codex_remote_compaction_capability_for_provider(provider);

        doc["model_provider"] = toml_edit::value(proxy_provider_id);
        doc.as_table_mut().remove("base_url");
        // Codex can auto-resume a historical thread before the renderer-side
        // compatibility layer has replaced its persisted `model_provider =
        // "openai"`. Keep the active local proxy as the built-in OpenAI
        // fallback too, so that startup race cannot bypass CCSM's request and
        // response normalization. The top-level provider remains the managed
        // custom provider; this field is only a stale-session safety route.
        doc["openai_base_url"] = toml_edit::value(proxy_url.trim());
        doc.as_table_mut().remove("wire_api");
        doc.as_table_mut().remove("experimental_bearer_token");
        // A native catalog-only overlay cannot change OpenAI inference routing
        // or credentials. Drop all other incoming endpoints on takeover.
        let openai_catalog_override = doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .and_then(|providers| providers.get("openai"))
            .filter(|item| crate::codex_config::codex_builtin_openai_catalog_override(item))
            .cloned();
        doc.as_table_mut().remove("model_providers");
        doc["model_providers"] = toml_edit::table();
        if let Some(catalog_override) = openai_catalog_override {
            doc["model_providers"]["openai"] = catalog_override;
        }
        doc["model_providers"][proxy_provider_id] = toml_edit::table();
        doc["model_providers"][proxy_provider_id]["name"] = toml_edit::value(proxy_provider_name);
        doc["model_providers"][proxy_provider_id]["base_url"] = toml_edit::value(proxy_url.trim());
        doc["model_providers"][proxy_provider_id]["wire_api"] = toml_edit::value("responses");
        doc["model_providers"][proxy_provider_id]["supports_websockets"] = toml_edit::value(false);
        doc["model_providers"][proxy_provider_id]["request_max_retries"] =
            toml_edit::value(crate::codex_config::CODEX_MANAGED_REQUEST_MAX_RETRIES as i64);
        doc["model_providers"][proxy_provider_id]["stream_max_retries"] =
            toml_edit::value(crate::codex_config::CODEX_MANAGED_STREAM_MAX_RETRIES as i64);
        if let Some(capability) = remote_compaction_capability {
            doc["model_providers"][proxy_provider_id]["capabilities"] = toml_edit::table();
            doc["model_providers"][proxy_provider_id]["capabilities"]["remote_compaction"] =
                capability;
        }

        if is_multirouter {
            // 自定义 provider 不继承 Codex 内建 openai 的 capability defaults。
            doc["model_providers"][proxy_provider_id]["supports_standalone_web_search"] =
                toml_edit::value(true);
            let classified = provider
                .map(|provider| {
                    crate::proxy::providers::classify_codex_provider_auth_facade(
                        provider,
                        providers_by_id,
                        pool_policy,
                    )
                })
                .unwrap_or(crate::proxy::providers::CodexMultiRouterAuthFacade::LegacyPreserved);
            let facade = match classified {
                crate::proxy::providers::CodexMultiRouterAuthFacade::LegacyPreserved => {
                    legacy_facade.unwrap_or(
                        crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged,
                    )
                }
                facade => facade,
            };
            Self::apply_codex_multirouter_auth_facade_to_doc(&mut doc, proxy_provider_id, facade);
            let providers = doc["model_providers"]
                .as_table_mut()
                .expect("CCSM creates model_providers as a TOML table");
            crate::codex_config::install_codex_custom_history_proxy_alias(
                providers,
                proxy_provider_id,
            )
            .map_err(|error| format!("生成 Codex 历史 Provider 兼容路由失败: {error}"))?;
        } else {
            // 普通第三方 provider 没有 route 级凭据所有权，继续让 CCSM 统一注入。
            doc["model_providers"][proxy_provider_id]["requires_openai_auth"] =
                toml_edit::value(true);
            doc["model_providers"][proxy_provider_id]["experimental_bearer_token"] =
                toml_edit::value(PROXY_TOKEN_PLACEHOLDER);
        }

        if let Some(upstream_model) =
            provider.and_then(crate::proxy::providers::codex_provider_upstream_model)
        {
            doc["model"] = toml_edit::value(upstream_model);
        }

        crate::codex_config::set_codex_respect_system_proxy(&mut doc, respect_system_proxy)
            .map_err(|error| format!("生成 Codex 系统代理策略失败: {error}"))?;

        Ok(doc.to_string())
    }

    fn codex_provider_uses_account_pool(
        provider: &Provider,
        providers_by_id: Option<&HashMap<String, Provider>>,
    ) -> bool {
        if provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_official_auth.as_ref())
            .is_some_and(|auth| auth.mode == crate::provider::CodexOfficialAuthMode::AccountPool)
        {
            return true;
        }
        provider
            .settings_config
            .pointer("/codexRouting/routes")
            .and_then(Value::as_array)
            .is_some_and(|routes| {
                routes.iter().any(|route| {
                    let target_uses_pool =
                        crate::proxy::providers::codex_route_target_provider_id_from_route(route)
                            .and_then(|target_provider_id| providers_by_id?.get(target_provider_id))
                            .and_then(|target_provider| target_provider.meta.as_ref())
                            .and_then(|meta| meta.codex_official_auth.as_ref())
                            .is_some_and(|auth| {
                                auth.mode == crate::provider::CodexOfficialAuthMode::AccountPool
                            });
                    route
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .is_none_or(|enabled| enabled)
                        && (target_uses_pool
                            || codex_route_auth_source(route) == Some("account_pool"))
                })
            })
    }

    fn legacy_codex_multirouter_auth_facade(
        doc: &DocumentMut,
        provider_id: &str,
    ) -> crate::proxy::providers::CodexMultiRouterAuthFacade {
        // Native official routing uses Codex's built-in `openai` bucket, which
        // intentionally has no `[model_providers.openai]` table. Its top-level
        // local base URL is the ownership marker for the native facade.
        if provider_id == "openai"
            && doc
                .get("openai_base_url")
                .and_then(|value| value.as_str())
                .is_some()
        {
            return crate::proxy::providers::CodexMultiRouterAuthFacade::NativeMixed;
        }
        let provider = doc
            .get("model_providers")
            .and_then(|providers| providers.get(provider_id));
        let has_proxy_token = provider
            .and_then(|provider| provider.get("experimental_bearer_token"))
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty())
            || doc
                .get("experimental_bearer_token")
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.trim().is_empty());
        let requires_openai_auth = provider
            .and_then(|provider| provider.get("requires_openai_auth"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

        if requires_openai_auth && !has_proxy_token {
            crate::proxy::providers::CodexMultiRouterAuthFacade::NativeMixed
        } else {
            // 旧 CCSM 同时写 requires_openai_auth 和 PROXY_MANAGED；分类器按
            // FullyManaged 识别。投影时仍保留这两个字段，以维持 Desktop 登录
            // 表面并让本地代理继续收到占位凭据。
            crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged
        }
    }

    fn apply_codex_multirouter_auth_facade_to_doc(
        doc: &mut DocumentMut,
        provider_id: &str,
        facade: crate::proxy::providers::CodexMultiRouterAuthFacade,
    ) {
        Self::apply_codex_auth_facade_to_doc(doc, provider_id, facade, Some("router"));
    }

    fn apply_codex_auth_facade_to_doc(
        doc: &mut DocumentMut,
        provider_id: &str,
        facade: crate::proxy::providers::CodexMultiRouterAuthFacade,
        native_proxy_mode: Option<&str>,
    ) {
        let provider = &mut doc["model_providers"][provider_id];
        match facade {
            crate::proxy::providers::CodexMultiRouterAuthFacade::NativeMixed => {
                provider["requires_openai_auth"] = toml_edit::value(true);
                provider
                    .as_table_like_mut()
                    .expect("new provider is a TOML table")
                    .remove("experimental_bearer_token");
                if let Some(proxy_mode) = native_proxy_mode {
                    let mut headers = toml_edit::InlineTable::new();
                    headers.insert("x-cc-switch-proxy-mode", toml_edit::Value::from(proxy_mode));
                    provider["http_headers"] =
                        toml_edit::Item::Value(toml_edit::Value::InlineTable(headers));
                } else {
                    provider
                        .as_table_like_mut()
                        .expect("new provider is a TOML table")
                        .remove("http_headers");
                }
            }
            crate::proxy::providers::CodexMultiRouterAuthFacade::FullyManaged
            | crate::proxy::providers::CodexMultiRouterAuthFacade::LegacyPreserved => {
                // Codex Desktop 的账号、用量与退出登录入口由 `requires_openai_auth`
                // 驱动。即使真实上游凭据由 CCSM/目标 provider 托管，也必须保留这个
                // 门面，同时继续用 PROXY_MANAGED 占位符命中本地代理；否则升级后用户
                // 会看不到登录账号且无法退出或重新登录。
                provider["requires_openai_auth"] = toml_edit::value(true);
                provider["experimental_bearer_token"] = toml_edit::value(PROXY_TOKEN_PLACEHOLDER);
                provider
                    .as_table_like_mut()
                    .expect("new provider is a TOML table")
                    .remove("http_headers");
            }
        }
    }

    /// 判断当前 Codex provider 是否是启用中的 MultiRouter。
    ///
    /// takeover 写入 live config 时，普通第三方 provider 继续压到 `custom`，而
    /// MultiRouter 需要恢复稳定的 `codex_model_router_v2` 桶。Codex 候选列表由
    /// `model_catalog_json` 提供，provider id 只用于历史/线程归属，不能随构建漂移。
    /// 这里只读取 cc-switch 私有的 `codexRouting` 配置，不访问数据库，也不改变 route 状态。
    fn codex_provider_has_enabled_routing(provider: Option<&Provider>) -> bool {
        let Some(routing) =
            provider.and_then(|provider| provider.settings_config.get("codexRouting"))
        else {
            return false;
        };
        if routing
            .get("enabled")
            .and_then(|value| value.as_bool())
            .is_some_and(|enabled| !enabled)
        {
            return false;
        }
        routing
            .get("routes")
            .and_then(|value| value.as_array())
            .is_some_and(|routes| !routes.is_empty())
    }

    fn sync_codex_model_catalog_projection_flag(
        live_config: &mut Value,
        provider: Option<&Provider>,
    ) {
        let Some(provider) = provider else {
            return;
        };

        let should_project =
            crate::codex_multirouter::catalog::provider_catalog_projection_enabled(provider);

        if !should_project {
            if let Some(root) = live_config.as_object_mut() {
                root.remove("modelCatalog");
            }
            return;
        }

        let model_catalog = crate::codex_multirouter::catalog::read_provider_catalog(provider)
            .cloned()
            .unwrap_or_else(|| json!({ "models": [] }));

        if let Some(root) = live_config.as_object_mut() {
            root.insert("modelCatalog".to_string(), model_catalog);
        }
    }

    fn read_claude_live(&self) -> Result<Value, String> {
        let path = get_claude_settings_path();
        if !path.exists() {
            return Err("Claude 配置文件不存在".to_string());
        }

        let mut value: Value =
            read_json_file(&path).map_err(|e| format!("读取 Claude 配置失败: {e}"))?;

        if value.is_null() {
            value = json!({});
        }

        if !value.is_object() {
            let kind = match &value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            return Err(format!(
                "Claude 配置文件格式错误：根节点必须是 JSON 对象（当前为 {kind}），路径: {}",
                path.display()
            ));
        }

        Ok(value)
    }

    fn write_claude_live(&self, config: &Value) -> Result<(), String> {
        let path = get_claude_settings_path();
        let mut settings = crate::services::provider::sanitize_claude_settings_for_live(config);
        if let Err(error) = crate::env_injection::inject_owned_into_claude_live(&mut settings) {
            log::warn!("Claude environment injection could not be reapplied: {error}");
        }
        write_json_file(&path, &settings).map_err(|e| format!("写入 Claude 配置失败: {e}"))
    }

    fn read_codex_live(&self) -> Result<Value, String> {
        crate::codex_config::read_codex_live_settings()
            .map_err(|e| format!("读取 Codex Live 配置失败: {e}"))
    }

    fn capture_live_backup_catalog(app_type: &AppType, mut config: Value) -> Result<Value, String> {
        if matches!(app_type, AppType::Codex) {
            let config_text = config
                .get("config")
                .and_then(Value::as_str)
                .ok_or_else(|| "Codex Live 备份缺少 config.toml 内容".to_string())?;
            if let Some(catalog) =
                crate::codex_config::read_codex_model_catalog_snapshot(config_text)
                    .map_err(|e| format!("读取 Codex Live 模型目录备份失败: {e}"))?
            {
                config[CODEX_BACKUP_CATALOG_SNAPSHOT] = catalog;
            }
        }
        Ok(config)
    }

    fn write_codex_live(&self, config: &Value) -> Result<(), String> {
        self.write_codex_live_verbatim(config)
    }

    #[cfg(test)]
    fn write_codex_live_for_provider(
        &self,
        config: &Value,
        provider: Option<&Provider>,
    ) -> Result<(), String> {
        self.write_codex_live_for_provider_with_projection(config, provider, None, None)
    }

    fn write_codex_live_for_provider_with_projection(
        &self,
        config: &Value,
        provider: Option<&Provider>,
        projection_artifact: Option<
            &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
        >,
        edit: Option<&CodexCommonConfigEdit>,
    ) -> Result<(), String> {
        let Some(provider) = provider else {
            if crate::settings::preserve_codex_official_auth_on_switch() {
                if let (Some(auth), Some(config_str)) = (
                    config.get("auth"),
                    config.get("config").and_then(|v| v.as_str()),
                ) {
                    if auth.get("OPENAI_API_KEY").and_then(|v| v.as_str())
                        == Some(PROXY_TOKEN_PLACEHOLDER)
                    {
                        let live_config = crate::codex_config::prepare_codex_provider_live_config(
                            auth, config_str,
                        )
                        .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
                        let merged_config =
                            crate::codex_config::merge_codex_provider_config_with_live(
                                &live_config,
                            )
                            .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
                        crate::codex_config::write_codex_live_config_atomic(Some(&merged_config))
                            .map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
                        return Ok(());
                    }
                }
            }

            return self.write_codex_live_verbatim(config);
        };

        let auth = config
            .get("auth")
            .ok_or_else(|| "Codex 配置缺少 auth 字段".to_string())?;
        let config_str = config.get("config").and_then(|v| v.as_str());
        let profile = crate::proxy::providers::resolve_codex_catalog_tool_profile(provider);

        let config_for_projection =
            Self::codex_settings_for_model_catalog_projection(config, Some(provider));

        let provider_context =
            crate::codex_config::codex_provider_classification_context(self.db.as_ref())
                .map_err(|e| format!("读取 Codex Provider 分类上下文失败: {e}"))?;
        crate::codex_config::write_codex_provider_live_with_catalog(
            &config_for_projection,
            provider.category.as_deref(),
            auth,
            config_str,
            profile,
            Some(&provider_context),
            Some(provider),
            projection_artifact,
            edit,
        )
        .map_err(|e| format!("写入 Codex 配置失败: {e}"))
    }

    fn codex_auth_has_proxy_placeholder(auth: &Value) -> bool {
        auth.get("OPENAI_API_KEY").and_then(|v| v.as_str()) == Some(PROXY_TOKEN_PLACEHOLDER)
    }

    /// OpenAI account state, not generic credential presence: Bedrock credentials
    /// outrank a stale API key but cannot authenticate an OpenAI account probe.
    fn codex_auth_has_openai_account(auth: &Value) -> bool {
        let present = |key: &str| auth.get(key).is_some_and(|value| !value.is_null());
        let token = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
        let material = |value: &Value| match value {
            Value::String(text) => !text.trim().is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::Array(items) => !items.is_empty(),
            _ => false,
        };
        let mode = match auth.get("auth_mode").filter(|value| !value.is_null()) {
            Some(value) => value.as_str().unwrap_or("invalid"),
            None if present("personal_access_token") => "personalAccessToken",
            None if present("bedrock_api_key") => "bedrockApiKey",
            None if present("bedrock_access_keys") => "bedrockAccessKeys",
            None if present("OPENAI_API_KEY") => "apikey",
            None => "chatgpt",
        };
        match mode {
            "apikey" => crate::codex_config::extract_codex_auth_api_key(auth)
                .is_some_and(|key| key != PROXY_TOKEN_PLACEHOLDER),
            "personalAccessToken" => auth.get("personal_access_token").is_some_and(token),
            "agentIdentity" => auth.get("agent_identity").is_some_and(material),
            "chatgpt" | "chatgptAuthTokens" => auth
                .get("tokens")
                .and_then(Value::as_object)
                .is_some_and(|tokens| {
                    ["access_token", "id_token", "refresh_token"]
                        .iter()
                        .any(|key| tokens.get(*key).is_some_and(token))
                }),
            _ => false,
        }
    }

    fn align_codex_takeover_login(
        config_text: &str,
        provider: Option<&Provider>,
    ) -> Result<String, String> {
        // MultiRouter and official providers have a separate auth facade owner.
        // In particular, never hide the managed pool's Desktop account UI.
        if Self::codex_provider_has_enabled_routing(provider)
            || provider.is_some_and(crate::proxy::providers::is_codex_official_provider)
            || provider.is_some_and(Provider::is_codex_oauth)
        {
            return Ok(config_text.to_string());
        }
        let mut doc = config_text
            .parse::<DocumentMut>()
            .map_err(|error| format!("Invalid Codex takeover config: {error}"))?;
        let login = if provider.is_some_and(|p| p.is_xai_oauth() || p.is_github_copilot()) {
            Some(false)
        } else {
            match doc
                .get("cli_auth_credentials_store")
                .map(Item::as_str)
                .unwrap_or(Some("file"))
            {
                Some("file") => Some(
                    read_json_file(&crate::codex_config::get_codex_auth_path())
                        .ok()
                        .is_some_and(|auth| Self::codex_auth_has_openai_account(&auth)),
                ),
                Some("ephemeral") => Some(false),
                // Disk cannot determine a keyring-backed login.
                _ => None,
            }
        };
        let Some(login) = login else {
            return Ok(config_text.to_string());
        };
        let Some(id) = doc
            .get("model_provider")
            .and_then(Item::as_str)
            .map(str::to_string)
        else {
            return Ok(config_text.to_string());
        };
        // Also protect the router identity when invoked without Provider context.
        if matches!(
            id.as_str(),
            "openai" | "codex_model_router_v2" | "ollama" | "lmstudio"
        ) {
            return Ok(config_text.to_string());
        }
        if let Some(table) = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(&id))
            .and_then(Item::as_table_like_mut)
        {
            if table
                .get("experimental_bearer_token")
                .and_then(Item::as_str)
                == Some(PROXY_TOKEN_PLACEHOLDER)
            {
                table.insert("requires_openai_auth", toml_edit::value(login));
            }
        }
        Ok(doc.to_string())
    }

    fn write_codex_takeover_live_for_provider(
        &self,
        config: &Value,
        provider: Option<&Provider>,
    ) -> Result<(), String> {
        self.write_codex_takeover_live_for_provider_with_edit(config, provider, None)
    }

    fn write_codex_takeover_live_for_provider_with_edit(
        &self,
        config: &Value,
        provider: Option<&Provider>,
        edit: Option<&CodexTakeoverCommonEdit<'_>>,
    ) -> Result<(), String> {
        let (projected_provider, projection_artifact) =
            self.codex_provider_with_projected_model_catalog(provider)?;
        self.write_codex_takeover_live_with_projection(
            config,
            projected_provider.as_ref(),
            projection_artifact.as_ref(),
            edit,
        )
    }

    fn write_codex_takeover_live_for_activation(
        &self,
        config: &Value,
        provider: &Provider,
        capture_activation: bool,
        edit: Option<&CodexTakeoverCommonEdit<'_>>,
    ) -> Result<Option<ActivationProjection>, String> {
        if !capture_activation
            || !crate::services::provider::ProviderService::is_codex_schema_v2_router(
                &AppType::Codex,
                provider,
            )
        {
            self.write_codex_takeover_live_for_provider_with_edit(config, Some(provider), edit)?;
            return Ok(None);
        }

        let _publish_guard = crate::codex_multirouter::projection::lock_projection_publication();
        let written = ActivationProjection::build(&self.db, &provider.id)
            .map_err(|error| format!("构建 Codex MultiRouter 模型目录投影失败: {error}"))?;
        let projected_provider = Self::codex_provider_with_projection(provider, &written.artifact);
        self.write_codex_takeover_live_with_projection(
            config,
            Some(&projected_provider),
            Some(&written.artifact),
            edit,
        )?;
        Ok(Some(written))
    }

    fn write_codex_takeover_live_with_projection(
        &self,
        config: &Value,
        provider: Option<&Provider>,
        projection_artifact: Option<&CodexRoutingProjectionArtifact>,
        edit: Option<&CodexTakeoverCommonEdit<'_>>,
    ) -> Result<(), String> {
        let mut live_config = config.clone();
        if let Some(artifact) = projection_artifact {
            // Replace both inventory and provenance, never reuse a stale marker
            // from an earlier takeover snapshot.
            crate::codex_multirouter::projection::apply_projection_owned_settings(
                &mut live_config,
                &artifact.projection_settings,
            );
        } else if let (Some(provider), Some(root)) = (provider, live_config.as_object_mut()) {
            if let Some(model_catalog) =
                crate::codex_multirouter::catalog::read_provider_catalog(provider).cloned()
            {
                root.insert("modelCatalog".to_string(), model_catalog);
            }
        }
        let config = &live_config;
        // 接管态的 `PROXY_MANAGED` 只是本地代理门面 token，不能写入 auth.json。
        // 否则 Codex Desktop 会失去原始 ChatGPT OAuth 登录材料，表现为切换
        // MultiRouter/本地代理后要求重新登录。这里不再依赖兼容设置开关：只要是
        // 接管写入的占位符，就固定写入 config.toml 的 bearer token 并保留 auth.json。
        if config
            .get("auth")
            .filter(|auth| Self::codex_auth_has_proxy_placeholder(auth))
            .is_some()
        {
            let config_for_projection =
                Self::codex_settings_for_model_catalog_projection(config, provider);
            let config_str = config_for_projection
                .get("config")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // A loaded Provider owns catalog release; an unloaded snapshot with
            // no inline inventory must preserve its existing generated files.
            if provider.is_none()
                && crate::codex_multirouter::catalog::read_catalog(&config_for_projection).is_none()
            {
                let cfg = Self::align_codex_takeover_login(config_str, provider)?;
                let cfg = match edit {
                    Some(edit) => edit
                        .edit
                        .apply_without_mcp(&cfg)
                        .map_err(|error| error.to_string())?,
                    None => cfg,
                };
                return crate::codex_config::write_codex_live_config_atomic(Some(&cfg))
                    .map_err(|e| format!("写入 Codex 配置失败: {e}"));
            }
            let profile = provider
                .map(crate::proxy::providers::resolve_codex_catalog_tool_profile)
                .unwrap_or(crate::codex_config::CodexCatalogToolProfile::ProxyChat);
            let provider_context =
                crate::codex_config::codex_provider_classification_context(self.db.as_ref())
                    .map_err(|e| format!("读取 Codex Provider 分类上下文失败: {e}"))?;
            let is_official =
                provider.is_some_and(crate::codex_config::codex_provider_record_is_official);
            let logical_provider = provider.map(|provider| provider.id.as_str());
            return crate::codex_config::reconcile_codex_catalog_plan(
                &config_for_projection,
                Some(&provider_context),
                true,
                None,
                |live| {
                    // Rebuild the takeover route on every attempt so a native
                    // edit or removal during publication survives a retry.
                    let rebuilt = edit
                        .map(|edit| (edit.rebuild)(live))
                        .transpose()
                        .map_err(crate::error::AppError::Config)?;
                    let config_str = rebuilt.as_deref().unwrap_or(config_str);
                    // The takeover TOML already contains its auth facade. Apply
                    // provider migration using the credentials in that TOML.
                    let cfg = crate::codex_config::prepare_codex_provider_live_config(
                        &Value::Null,
                        config_str,
                    )?;
                    let cfg = Self::align_codex_takeover_login(&cfg, provider)
                        .map_err(crate::error::AppError::Config)?;
                    let cfg = match edit {
                        Some(edit) => edit.edit.apply_without_mcp(&cfg)?,
                        None => cfg,
                    };
                    crate::codex_config::plan_codex_config_with_model_catalog(
                        &config_for_projection,
                        &cfg,
                        profile,
                        Some(&provider_context),
                        projection_artifact,
                        crate::codex_config::CodexCatalogOwner {
                            logical_provider,
                            is_official,
                        },
                    )
                },
            )
            .map(|_| ())
            .map_err(|e| format!("写入 Codex 配置失败: {e}"));
        }

        self.write_codex_live_for_provider_with_projection(
            config,
            provider,
            projection_artifact,
            edit.map(|edit| edit.edit),
        )
    }

    /// V2 MultiRouter 的 live catalog 与依赖指纹必须来自当前 Provider 目录重新编译的投影。
    fn codex_provider_with_projected_model_catalog(
        &self,
        provider: Option<&Provider>,
    ) -> Result<
        (
            Option<Provider>,
            Option<crate::codex_multirouter::projection::CodexRoutingProjectionArtifact>,
        ),
        String,
    > {
        let Some(provider) = provider else {
            return Ok((None, None));
        };
        let is_v2_router = crate::codex_multirouter::schema::CodexRoutingDocument::parse(
            provider
                .settings_config
                .get("codexRouting")
                .unwrap_or(&serde_json::Value::Null),
        )
        .is_ok_and(|document| {
            matches!(
                document,
                crate::codex_multirouter::schema::CodexRoutingDocument::V2(_)
            )
        });
        if !is_v2_router {
            return Ok((Some(provider.clone()), None));
        }

        let artifact = crate::codex_multirouter::projection::build_projection_artifact(
            self.db.as_ref(),
            &provider.id,
        )
        .map_err(|error| format!("构建 Codex MultiRouter 模型目录投影失败: {error}"))?;
        let projected = Self::codex_provider_with_projection(provider, &artifact);
        Ok((Some(projected), Some(artifact)))
    }

    fn codex_provider_with_projection(
        provider: &Provider,
        artifact: &CodexRoutingProjectionArtifact,
    ) -> Provider {
        let mut projected = provider.clone();
        crate::codex_multirouter::projection::apply_projection_owned_settings(
            &mut projected.settings_config,
            &artifact.projection_settings,
        );
        projected
    }

    /// 根据 provider meta 决定 `modelCatalog` 是否参与 live 投射；目录元数据仍保存在 DB。
    fn codex_settings_for_model_catalog_projection(
        config: &Value,
        provider: Option<&Provider>,
    ) -> Value {
        let Some(provider) = provider else {
            return config.clone();
        };
        let should_project =
            crate::codex_multirouter::catalog::provider_catalog_projection_enabled(provider);

        let mut next = config.clone();
        if should_project {
            if let Some(root) = next.as_object_mut() {
                for key in ["modelCatalog", "codexRouting", "codexRoutingProjection"] {
                    if !root.contains_key(key) {
                        let value = if key == "modelCatalog" {
                            crate::codex_multirouter::catalog::read_provider_catalog(provider)
                        } else {
                            provider.settings_config.get(key)
                        };
                        if let Some(value) = value {
                            root.insert(key.to_string(), value.clone());
                        }
                    }
                }
            }
            crate::codex_context::apply_official_context_defaults(provider, &mut next);
            return next;
        }

        if let Some(root) = next.as_object_mut() {
            root.remove("modelCatalog");
            root.remove("model_catalog");
        }
        next
    }

    /// 只在接管已经写入并验证成功后启动 Codex Desktop 的 best-effort 收尾。
    /// guardian/CDP 不属于 HTTP 路由事务，失败只记录诊断，不能反向破坏已验证接管。
    async fn run_post_takeover_lifecycle(
        &self,
        app_type: &AppType,
        desktop_repair: CodexDesktopRepair,
    ) {
        if !should_run_codex_post_takeover(app_type) {
            return;
        }
        let mut lifecycle = self.codex_guardian.lock().await;
        self.ensure_codex_guardian_started(&mut lifecycle, true);
        if let (CodexDesktopRepair::LaunchIfClosed, Some(handle)) =
            (desktop_repair, &lifecycle.handle)
        {
            handle.request_model_picker_repair();
        }
    }

    async fn ensure_managed_codex_guardian_started(&self) {
        let mut lifecycle = self.codex_guardian.lock().await;
        self.ensure_codex_guardian_started(&mut lifecycle, true);
    }

    pub(crate) async fn retain_codex_recovery_observer(&self) {
        let mut lifecycle = self.codex_guardian.lock().await;
        lifecycle.retain_observation = true;
        self.ensure_codex_guardian_started(&mut lifecycle, false);
    }

    pub(crate) async fn request_codex_usage_limit_refresh(
        &self,
    ) -> Result<(), codex_guardian::NativeUsageRefreshError> {
        let request = {
            let mut lifecycle = self.codex_guardian.lock().await;
            lifecycle.retain_observation = true;
            self.ensure_codex_guardian_started(&mut lifecycle, false);
            lifecycle
                .handle
                .as_ref()
                .ok_or(codex_guardian::NativeUsageRefreshError::ObserverUnavailable)?
                .request_native_usage_scan()
        };
        request.await
    }

    fn ensure_codex_guardian_started(
        &self,
        lifecycle: &mut CodexGuardianLifecycle,
        manage_model_picker: bool,
    ) {
        if let Some(handle) = lifecycle.handle.as_ref() {
            if manage_model_picker {
                handle.set_model_picker_management(true);
            }
            return;
        }

        run_automatic_codex_desktop_effect(|| {
            let handle = codex_guardian::start_codex_guardian(manage_model_picker);
            log::info!("Codex 守护: 已启动生命周期监测");
            // 定期同步状态到 ProxyService 字段，供 Tauri command 读取
            let handle_status = handle.status.clone();
            let status = self.codex_guardian_status.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    let snapshot = handle_status.lock().await.clone();
                    let active = snapshot.active;
                    *status.lock().await = snapshot;
                    if !active {
                        break;
                    }
                }
            });
            lifecycle.handle = Some(handle);
        });
    }

    async fn on_codex_takeover_disabled(&self, already_disabled: bool) {
        let mut lifecycle = self.codex_guardian.lock().await;
        if lifecycle.retain_observation {
            if let Some(handle) = lifecycle.handle.as_ref() {
                handle.set_model_picker_management(false);
            }
        } else if already_disabled {
            // On the first disable, the takeover guardian can reconcile the
            // picker against the restored live configuration.
            if let Some(handle) = lifecycle.handle.take() {
                handle.stop();
                log::info!("Codex 守护: 已停止生命周期监测");
            }
        }
    }
    fn write_codex_live_verbatim(&self, config: &Value) -> Result<(), String> {
        self.write_codex_live_snapshot(config, true)
    }

    fn write_codex_live_snapshot(
        &self,
        config: &Value,
        merge_existing_config: bool,
    ) -> Result<(), String> {
        use crate::codex_config::{self, get_codex_auth_path, get_codex_config_path};

        let auth = config.get("auth");
        let config_str = config.get("config").and_then(|v| v.as_str());
        let catalog_snapshot = config.get(CODEX_BACKUP_CATALOG_SNAPSHOT);
        let has_inline_catalog = crate::codex_multirouter::catalog::read_catalog(config).is_some();
        if catalog_snapshot.is_some() && (config_str.is_none() || has_inline_catalog) {
            return Err("Codex 模型目录备份需要对应的原始 config.toml".to_string());
        }
        let preserve_oauth = read_json_file(&get_codex_auth_path())
            .ok()
            .is_some_and(|auth| codex_config::codex_auth_has_oauth_login_material(&auth));
        let Some(config_str) = config_str else {
            if let Some(auth) = auth.filter(|_| !preserve_oauth) {
                write_json_file(&get_codex_auth_path(), auth)
                    .map_err(|e| format!("写入 Codex auth 失败: {e}"))?;
            }
            return Ok(());
        };

        let build_config = |live: Option<&str>| {
            let cfg = match (live, has_inline_catalog) {
                (Some(live), true) => {
                    codex_config::merge_codex_provider_config_texts(live, config_str)?
                }
                (Some(live), false) => {
                    codex_config::merge_codex_provider_config_texts_preserving_desktop_settings(
                        live, config_str,
                    )?
                }
                (None, _) => config_str.to_string(),
            };
            // Keep the working login in auth.json and restore the backed-up
            // API key as a bearer token on its provider.
            if let Some(auth) = auth.filter(|auth| {
                preserve_oauth
                    && codex_config::extract_codex_auth_api_key(auth).is_some()
                    && !cfg.trim().is_empty()
            }) {
                return codex_config::prepare_codex_provider_live_config(auth, &cfg);
            }
            Ok(cfg)
        };
        let auth = auth
            .filter(|auth| !preserve_oauth && !auth.as_object().is_some_and(|obj| obj.is_empty()));

        // Provider-rebuilt backups contain inventory, including an empty
        // catalog. Project from the merged config after auth and provider
        // migration, even when the restore leaves auth.json alone.
        if has_inline_catalog {
            return codex_config::reconcile_codex_catalog_from_provider_backup_without_provider_context(
                config,
                auth,
                |live| build_config(merge_existing_config.then_some(live)),
            )
            .map_err(|e| format!("写入 Codex 配置失败: {e}"));
        }

        // Raw snapshots carry the existing catalog pointer. Prefer the
        // matching captured catalog when a backup includes it.
        let live = merge_existing_config
            .then(codex_config::read_codex_config_text)
            .transpose()
            .map_err(|e| format!("读取 Codex 配置失败: {e}"))?;
        let cfg = build_config(live.as_deref()).map_err(|e| format!("写入 Codex 配置失败: {e}"))?;
        // A normal takeover exit publishes a merge of the backup and current
        // preferences. A failed direct-write hot switch restores the snapshot.
        let cfg = if merge_existing_config {
            codex_config::filter_retired_codex_live_settings(cfg)
                .map_err(|e| format!("写入 Codex 配置失败: {e}"))?
        } else {
            cfg
        };
        if let Some(catalog) = catalog_snapshot {
            return codex_config::restore_codex_model_catalog_snapshot(catalog, &cfg, auth)
                .map_err(|e| format!("写入 Codex 模型目录备份失败: {e}"));
        }

        if let Some(auth) = auth {
            codex_config::write_codex_live_atomic(auth, Some(&cfg))
                .map_err(|e| format!("写入 Codex 配置失败: {e}"))
        } else {
            crate::config::write_text_file(&get_codex_config_path(), &cfg)
                .map_err(|e| format!("写入 Codex config 失败: {e}"))
        }
    }

    fn read_gemini_live(&self) -> Result<Value, String> {
        use crate::gemini_config::{env_to_json, get_gemini_env_path, read_gemini_env};

        let env_path = get_gemini_env_path();
        if !env_path.exists() {
            return Err("Gemini .env 文件不存在".to_string());
        }

        let env_map = read_gemini_env().map_err(|e| format!("读取 Gemini env 失败: {e}"))?;
        Ok(env_to_json(&env_map))
    }

    fn write_gemini_live(&self, config: &Value) -> Result<(), String> {
        use crate::gemini_config::{json_to_env, write_gemini_env_atomic};

        let env_map = json_to_env(config).map_err(|e| format!("转换 Gemini 配置失败: {e}"))?;
        write_gemini_env_atomic(&env_map).map_err(|e| format!("写入 Gemini env 失败: {e}"))?;
        Ok(())
    }

    fn read_grok_live(&self) -> Result<Value, String> {
        crate::grok_config::read_grok_live_settings()
            .map_err(|e| format!("读取 Grok Build 配置失败: {e}"))
    }

    fn write_grok_live(&self, config: &Value) -> Result<(), String> {
        crate::grok_config::write_grok_live_settings(config)
            .map_err(|e| format!("写入 Grok Build 配置失败: {e}"))
    }

    // ==================== 原有方法 ====================

    /// 获取服务器状态
    pub(crate) async fn codex_admission_snapshot(
        &self,
    ) -> Option<crate::proxy::provider_router::CodexAdmissionSnapshot> {
        let server = self.server.read().await;
        match server.as_ref() {
            Some(server) => Some(server.codex_admission_snapshot().await),
            None => None,
        }
    }

    pub async fn get_status(&self) -> Result<ProxyStatus, String> {
        if let Some(server) = self.server.read().await.as_ref() {
            Ok(server.get_status().await)
        } else {
            // 服务器未运行时返回默认状态
            Ok(ProxyStatus {
                running: false,
                listener_role: Some(ProxyListenerRole::Takeover),
                ..Default::default()
            })
        }
    }

    /// 获取代理配置
    pub async fn get_config(&self) -> Result<ProxyConfig, String> {
        self.db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))
    }

    /// 更新代理配置
    pub async fn update_config(&self, config: &ProxyConfig) -> Result<(), String> {
        // A listener change republishes the new port into each enabled app's
        // Live config. Use the same lock order as Stop and Restore so this
        // cannot republish proxy settings after a concurrent app disables it.
        let _switch_guards = self.lock_takeover_apps().await;
        let _transition = self.takeover_transition.write().await;

        // 记录旧配置用于判定是否需要重启
        let previous = self
            .db
            .get_proxy_config()
            .await
            .map_err(|e| format!("获取代理配置失败: {e}"))?;

        // 保存到数据库（保持 live_takeover_active 状态不变）
        let mut new_config = config.clone();
        new_config.live_takeover_active = previous.live_takeover_active;

        self.db
            .update_proxy_config(new_config.clone())
            .await
            .map_err(|e| format!("保存代理配置失败: {e}"))?;

        // 检查服务器当前状态
        let mut server_guard = self.server.write().await;
        if server_guard.is_none() {
            return Ok(());
        }

        // 判断是否需要重启（地址或端口变更）
        let require_restart = new_config.listen_address != previous.listen_address
            || new_config.listen_port != previous.listen_port;

        if require_restart {
            if let Some(server) = server_guard.take() {
                server
                    .stop()
                    .await
                    .map_err(|e| format!("重启前停止代理服务器失败: {e}"))?;
            }

            let app_handle = self.app_handle.read().await.clone();
            let new_server = ProxyServer::new(new_config.clone(), self.db.clone(), app_handle);
            let info = new_server
                .start()
                .await
                .map_err(|e| format!("重启代理服务器失败: {e}"))?;
            if let Err(e) = self
                .persist_ephemeral_listen_port_if_needed(&new_config, info.port)
                .await
            {
                let _ = new_server.stop().await;
                return Err(e);
            }

            *server_guard = Some(new_server);
            log::info!("代理配置已更新，服务器已自动重启应用最新配置");

            // 如果当前存在任意 app 的 Live 接管，需要同步更新 Live 中的代理地址（否则客户端仍指向旧端口）
            drop(server_guard);
            if let Ok(takeover) = self.get_takeover_status().await {
                let mut updated_any = false;

                if takeover.claude {
                    self.takeover_live_config_best_effort(&AppType::Claude)
                        .await?;
                    updated_any = true;
                }
                if takeover.codex {
                    self.takeover_live_config_best_effort(&AppType::Codex)
                        .await?;
                    updated_any = true;
                }
                if takeover.gemini {
                    self.takeover_live_config_best_effort(&AppType::Gemini)
                        .await?;
                    updated_any = true;
                }
                if takeover.grokbuild {
                    self.takeover_live_config_best_effort(&AppType::GrokBuild)
                        .await?;
                    updated_any = true;
                }

                if updated_any {
                    log::info!("已同步更新 Live 配置中的代理地址");
                }
            }

            return Ok(());
        } else if let Some(server) = server_guard.as_ref() {
            server.apply_runtime_config(&new_config).await;
            log::info!("代理配置已实时应用，无需重启代理服务器");
        }

        Ok(())
    }

    /// 检查服务器是否正在运行
    pub async fn is_running(&self) -> bool {
        self.server.read().await.is_some()
    }

    /// 热更新熔断器配置
    ///
    /// 如果代理服务器正在运行，将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: crate::proxy::CircuitBreakerConfig,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server.update_circuit_breaker_configs(config).await;
            log::info!("已热更新运行中的熔断器配置");
        } else {
            log::debug!("代理服务器未运行，熔断器配置将在下次启动时生效");
        }
        Ok(())
    }

    /// 热更新指定应用的熔断器配置
    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: crate::proxy::CircuitBreakerConfig,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server
                .update_circuit_breaker_config_for_app(app_type, config)
                .await;
            log::info!("已热更新 {app_type} 运行中的熔断器配置");
        } else {
            log::debug!("{app_type} 熔断器配置将在下次代理启动时生效");
        }
        Ok(())
    }

    /// 重置指定 Provider 的熔断器
    ///
    /// 如果代理服务器正在运行，立即重置内存中的熔断器状态
    pub async fn reset_provider_circuit_breaker(
        &self,
        provider_id: &str,
        app_type: &str,
    ) -> Result<(), String> {
        if let Some(server) = self.server.read().await.as_ref() {
            server
                .reset_provider_circuit_breaker(provider_id, app_type)
                .await;
            log::info!("已重置 Provider {provider_id} (app: {app_type}) 的熔断器");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_multirouter::projection::ensure_codex_multirouter_projection;
    use crate::provider::ProviderMeta;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    struct TempHome {
        #[allow(dead_code)]
        dir: TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TempHome {
        fn new() -> Self {
            let dir = TempDir::new().expect("failed to create temp home");
            let original_home = env::var("HOME").ok();
            let original_userprofile = env::var("USERPROFILE").ok();
            let original_test_home = env::var("CC_SWITCH_TEST_HOME").ok();

            env::set_var("HOME", dir.path());
            env::set_var("USERPROFILE", dir.path());
            env::set_var("CC_SWITCH_TEST_HOME", dir.path());

            Self {
                dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => env::set_var("HOME", value),
                None => env::remove_var("HOME"),
            }

            match &self.original_userprofile {
                Some(value) => env::set_var("USERPROFILE", value),
                None => env::remove_var("USERPROFILE"),
            }

            match &self.original_test_home {
                Some(value) => env::set_var("CC_SWITCH_TEST_HOME", value),
                None => env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    fn assert_env_str(env: &Map<String, Value>, key: &str, expected: Option<&str>) {
        assert_eq!(env.get(key).and_then(|value| value.as_str()), expected);
    }

    #[tokio::test]
    async fn takeover_urls_reject_legacy_network_bind_and_format_ipv6_loopback() {
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        // Simulate an imported pre-guard configuration without using the guarded writer.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute("UPDATE proxy_config SET listen_address = '0.0.0.0'", [])
                .unwrap();
        }
        assert!(service.build_proxy_urls().await.is_err());
        assert!(service.start().await.is_err());
        assert!(service.server.read().await.is_none());
        let mut config = db.get_global_proxy_config().await.unwrap();
        config.listen_address = "[::1]".into();
        db.update_global_proxy_config(config).await.unwrap();
        assert_eq!(
            service.build_proxy_urls().await.unwrap(),
            ("http://[::1]:15721".into(), "http://[::1]:15721/v1".into())
        );
    }

    #[test]
    fn stale_listener_owner_pid_ignores_a_live_owner() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("listener address").port();
        assert_eq!(ProxyService::stale_listener_owner_pid(port), None);
    }

    #[tokio::test]
    #[serial]
    #[cfg(target_os = "windows")]
    async fn release_stale_listener_holders_never_touches_foreign_children() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());

        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping", "-n", "11", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn foreign child");

        let released = service
            .release_stale_listener_holders(std::process::id(), 15999)
            .await
            .expect("release helper");
        assert_eq!(released, 0, "foreign children must never be terminated");
        let alive = crate::process_identity::process_identity(child.id()).is_some();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            alive,
            "foreign child must survive the stale-listener release"
        );
    }

    #[test]
    fn port_ownership_guard_errors_are_distinguishable_from_other_failures() {
        assert!(is_port_ownership_guard_error(
            "PORT_OWNERSHIP_GUARD: 代理端口 15721 的监听进程身份无法完整验证"
        ));
        assert!(is_port_ownership_guard_error(
            "   PORT_OWNERSHIP_GUARD: 端口已处理但接管校验失败"
        ));
        assert!(!is_port_ownership_guard_error(
            "启动代理服务器失败: 地址绑定失败: 127.0.0.1:15721 已被占用"
        ));
        assert!(!is_port_ownership_guard_error(""));
    }

    #[tokio::test]
    #[serial]
    async fn automatic_official_catalog_projection_refuses_when_codex_takeover_is_inactive() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);

        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(None, None)
                .await
                .expect_err("inactive takeover must not publish generated catalogs"),
            "takeover_not_active"
        );
    }

    #[tokio::test]
    #[serial]
    async fn pending_takeover_restore_keeps_one_bounded_intent() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());

        assert!(service.pending_takeover_restore.lock().await.is_none());

        service
            .schedule_pending_takeover_restore("codex", std::time::Duration::from_secs(60))
            .await;
        {
            let slot = service.pending_takeover_restore.lock().await;
            let pending = slot.as_ref().expect("pending intent registered");
            assert_eq!(pending.app_type, "codex");
            assert_eq!(pending.attempts, 0);
            assert!(pending.last_error.is_none());
        }

        // 同一 app 重复登记只刷新截止时间，不叠加多个意图。
        service
            .schedule_pending_takeover_restore("codex", std::time::Duration::from_secs(90))
            .await;
        assert_eq!(
            service
                .pending_takeover_restore
                .lock()
                .await
                .as_ref()
                .map(|pending| pending.app_type.as_str()),
            Some("codex")
        );

        service
            .schedule_pending_takeover_restore("claude", std::time::Duration::from_secs(30))
            .await;
        assert_eq!(
            service
                .pending_takeover_restore
                .lock()
                .await
                .as_ref()
                .map(|pending| pending.app_type.as_str()),
            Some("claude")
        );

        // 超时后停止重试并丢弃意图，交回用户处理。
        service
            .schedule_pending_takeover_restore("codex", std::time::Duration::from_millis(0))
            .await;
        service.retry_pending_takeover_restore().await;
        assert!(service.pending_takeover_restore.lock().await.is_none());
    }

    #[tokio::test]
    #[serial]
    async fn pending_takeover_restore_recovers_once_the_blocking_port_frees_up() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));

        // 用普通监听占住配置端口，模拟覆盖安装后残留的、无法核验的占用者。
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blocker");
        let blocked_port = blocker.local_addr().expect("blocker address").port();
        let mut proxy_config = db.get_proxy_config().await.expect("get proxy config");
        proxy_config.listen_port = blocked_port;
        db.update_proxy_config(proxy_config)
            .await
            .expect("set blocked listen port");

        let service = ProxyService::new(db.clone());
        crate::codex_config::write_codex_live_atomic(&json!({}), Some("model = \"gpt-5.4\"\n"))
            .expect("seed codex live config");
        let mut provider = Provider::with_id(
            "codex-third".to_string(),
            "Third".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "third-key" },
                "config": "model_provider = \"third\"\n\n[model_providers.third]\nname = \"Third\"\nbase_url = \"https://third.example/v1\"\nwire_api = \"responses\"\n"
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        db.save_provider("codex", &provider)
            .expect("save codex provider");
        db.set_current_provider("codex", "codex-third")
            .expect("set db current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("codex-third"))
            .expect("set local current provider");

        db.set_proxy_takeover_enabled("codex", true)
            .expect("seed persisted startup intent");
        let pending_slot = service.pending_takeover_restore.lock().await;
        let startup = service.restore_takeover_at_startup("codex");
        tokio::pin!(startup);
        // Block just the intent registration. The DB flag is cleared when
        // startup reaches the handoff, while the switch lock must remain held.
        let disabled = async {
            while db.get_proxy_config_for_app("codex").await.unwrap().enabled {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = startup.as_mut() => panic!("startup bypassed the pending slot: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(15), disabled) => {
                result.expect("startup reached the retry handoff");
            }
        }
        assert!(service.is_switch_in_progress_for_app("codex").await);
        let shutdown = service.stop_with_restore();
        tokio::pin!(shutdown);
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        drop(pending_slot);

        let error = startup.await.expect_err("a blocked port must fail closed");
        assert!(
            is_port_ownership_guard_error(&error),
            "unexpected startup error: {error}"
        );
        shutdown.await.expect("stop after the startup handoff");
        assert!(service.pending_takeover_restore.lock().await.is_none());
        assert!(!service.is_running().await);
        service.codex_guardian.lock().await.handle = Some(GuardianHandle::for_test(false));

        service
            .schedule_pending_takeover_restore("codex", std::time::Duration::from_secs(60))
            .await;
        service.retry_pending_takeover_restore().await;
        {
            let slot = service.pending_takeover_restore.lock().await;
            let pending = slot.as_ref().expect("intent kept while still blocked");
            assert_eq!(pending.attempts, 1);
            assert!(
                pending
                    .last_error
                    .as_deref()
                    .is_some_and(is_port_ownership_guard_error),
                "retry must record the port-ownership failure"
            );
        }

        drop(blocker);
        service.retry_pending_takeover_restore().await;

        // 失败时带出 pending 现场（attempts + last_error）：此前 macOS CI 首跑
        // 只报 is_none() 断言，看不到恢复重试的具体错误。
        {
            let pending = service.pending_takeover_restore.lock().await.clone();
            assert!(
                pending.is_none(),
                "restore must consume the intent after the port frees up; pending: {pending:?}"
            );
        }
        assert!(
            service.is_running().await,
            "proxy must be serving again after the port frees up"
        );
        assert!(
            service
                .get_takeover_status()
                .await
                .expect("takeover status")
                .codex,
            "codex takeover must be restored automatically"
        );
        let guardian = service.codex_guardian.lock().await;
        let handle = guardian.handle.as_ref().expect("guardian");
        assert!(handle.manages_model_picker());
        assert!(!handle.has_pending_model_picker_repair());
    }

    #[test]
    fn upstream_pi_is_rejected_by_every_local_proxy_entrypoint_parser() {
        assert!(parse_local_proxy_app("pi").is_err());
        assert!(parse_local_proxy_app("opencode").is_err());
        assert_eq!(
            parse_local_proxy_app("codex").expect("Codex supports local proxy"),
            AppType::Codex
        );
    }

    async fn use_ephemeral_proxy_port(db: &Arc<Database>) {
        let mut proxy_config = db.get_proxy_config().await.expect("get test proxy config");
        proxy_config.listen_port = 0;
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config to an ephemeral port");
    }

    #[tokio::test]
    #[serial]
    async fn codex_managed_restart_and_startup_restore_attach_without_queuing_a_launch() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let state = Arc::new(crate::store::AppState::new(db.clone()));
        let service = &state.proxy_service;
        service.codex_guardian.lock().await.handle = Some(GuardianHandle::for_test(false));

        crate::codex_config::write_codex_live_atomic(&json!({}), Some("model = \"gpt-5.4\"\n"))
            .expect("seed Codex live config");
        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "fixture-key" },
                "config": "model_provider = \"deepseek\"\nmodel = \"deepseek-chat\"\n\n[model_providers.deepseek]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.com\"\nwire_api = \"responses\"\n"
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        db.save_provider("codex", &provider).expect("save provider");

        let switch_guard = service.lock_switch_for_app("codex").await;
        let switch_state = state.clone();
        tokio::task::spawn_blocking(move || {
            crate::services::provider::ProviderService::switch_for_codex_desktop_restart_locked(
                &switch_state,
                "deepseek",
            )
        })
        .await
        .expect("join provider switch")
        .expect("enable takeover through the explicit Desktop restart transaction");
        drop(switch_guard);

        assert!(
            service
                .get_takeover_status()
                .await
                .expect("takeover status")
                .codex
        );
        assert!(db
            .get_live_backup("codex")
            .await
            .expect("live backup")
            .is_some());
        assert!(service
            .live_takeover_matches_current_proxy(&AppType::Codex)
            .await
            .expect("current proxy"));
        {
            let guardian = service.codex_guardian.lock().await;
            let handle = guardian.handle.as_ref().expect("guardian");
            assert!(handle.manages_model_picker());
            assert!(!handle.has_pending_model_picker_repair());
        }

        assert!(service
            .restore_takeover_at_startup("codex")
            .await
            .expect("idempotent startup restore"));
        {
            let guardian = service.codex_guardian.lock().await;
            let handle = guardian.handle.as_ref().expect("guardian");
            assert!(handle.manages_model_picker());
            assert!(!handle.has_pending_model_picker_repair());
        }

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("manual takeover");
        {
            let guardian = service.codex_guardian.lock().await;
            let handle = guardian.handle.as_ref().expect("guardian");
            assert!(handle.has_pending_model_picker_repair());
        }
        service.stop_with_restore().await.expect("stop proxy");
    }

    #[test]
    fn atomic_takeover_requests_desktop_repair_only_for_codex() {
        assert!(should_run_codex_post_takeover(&AppType::Codex));
        assert!(!should_run_codex_post_takeover(&AppType::Claude));
        assert!(!should_run_codex_post_takeover(&AppType::Gemini));
    }

    #[test]
    fn unit_tests_do_not_dispatch_automatic_desktop_side_effects() {
        let dispatched = std::cell::Cell::new(false);
        run_automatic_codex_desktop_effect(|| dispatched.set(true));
        assert!(
            !dispatched.get(),
            "unit tests must not start real Desktop/CDP background work"
        );
    }

    #[tokio::test]
    async fn explicit_codex_unlock_keeps_recovery_observation_across_takeover_changes() {
        let service = ProxyService::new(Arc::new(Database::memory().expect("init db")));
        let observer = GuardianHandle::for_test(false);
        let observer_status = observer.status.clone();
        service.codex_guardian.lock().await.handle = Some(observer);
        service.retain_codex_recovery_observer().await;

        service.ensure_managed_codex_guardian_started().await;
        service.retain_codex_recovery_observer().await;
        {
            let lifecycle = service.codex_guardian.lock().await;
            let handle = lifecycle.handle.as_ref().expect("guardian");
            assert!(Arc::ptr_eq(&handle.status, &observer_status));
            assert!(handle.manages_model_picker());
            assert!(!handle.has_pending_model_picker_repair());
        }
        service
            .run_post_takeover_lifecycle(&AppType::Claude, CodexDesktopRepair::LaunchIfClosed)
            .await;
        {
            let lifecycle = service.codex_guardian.lock().await;
            let handle = lifecycle.handle.as_ref().expect("guardian");
            assert!(!handle.has_pending_model_picker_repair());
        }
        service
            .run_post_takeover_lifecycle(&AppType::Codex, CodexDesktopRepair::LaunchIfClosed)
            .await;
        {
            let lifecycle = service.codex_guardian.lock().await;
            let handle = lifecycle.handle.as_ref().expect("guardian");
            assert!(handle.has_pending_model_picker_repair());
        }

        service.on_codex_takeover_disabled(false).await;
        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("already disabled");
        let lifecycle = service.codex_guardian.lock().await;
        let handle = lifecycle.handle.as_ref().expect("retained observer");
        assert!(Arc::ptr_eq(&handle.status, &observer_status));
        assert!(!handle.manages_model_picker());
        assert!(!handle.has_pending_model_picker_repair());
    }

    #[tokio::test]
    #[serial]
    async fn conditional_stop_waits_for_takeover_commit_and_checks_current_state() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let mut config = db.get_proxy_config().await.expect("read listener settings");
        config.listen_port = 0;
        db.update_proxy_config(config)
            .await
            .expect("configure an ephemeral port");
        let service = ProxyService::new(db.clone());
        service.start().await.expect("start test listener");

        // An ongoing activation has selected the listener but has yet to
        // commit its enabled flag. The queued shutdown must see the commit.
        let transition = service.takeover_transition.read().await;
        let shutdown = service.stop_if_no_takeover();
        tokio::pin!(shutdown);
        assert!(futures::poll!(shutdown.as_mut()).is_pending());

        let mut app_config = db
            .get_proxy_config_for_app("gemini")
            .await
            .expect("read takeover settings");
        app_config.enabled = true;
        db.update_proxy_config_for_app(app_config.clone())
            .await
            .expect("commit takeover");
        drop(transition);
        shutdown.await.expect("check committed takeover");
        assert!(service.is_running().await);

        app_config.enabled = false;
        db.update_proxy_config_for_app(app_config)
            .await
            .expect("release takeover");
        db.conn
            .lock()
            .unwrap()
            .execute_batch("ALTER TABLE proxy_config RENAME TO failed_proxy_config")
            .expect("simulate an unavailable takeover table");
        assert!(service.stop_if_no_takeover().await.is_err());
        assert!(service.is_running().await);
        db.conn
            .lock()
            .unwrap()
            .execute_batch("ALTER TABLE failed_proxy_config RENAME TO proxy_config")
            .expect("restore the takeover table");

        service
            .stop_if_no_takeover()
            .await
            .expect("stop idle listener");
        assert!(!service.is_running().await);
        service.stop_if_no_takeover().await.expect("already idle");
        assert!(service.stop().await.is_err());
    }

    #[tokio::test]
    #[serial]
    async fn stop_and_restore_holds_codex_ownership_through_backup_retirement() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        let original = json!({
            "auth": { "OPENAI_API_KEY": "native-test-key" },
            "config": "model = \"native-model\"\n",
        });
        let taken_over = json!({
            "auth": { "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER },
            "config": "model = \"proxy-model\"\n",
        });
        db.save_live_backup("codex", &original.to_string())
            .await
            .expect("save original Codex configuration");
        service
            .write_codex_live_verbatim(&taken_over)
            .expect("seed taken-over Codex configuration");
        let live_before_stop = service.read_codex_live().expect("read the seeded config");
        db.set_proxy_takeover_enabled("codex", true)
            .expect("mark takeover enabled");

        // Gemini follows Codex in the shutdown lock order. Without an enclosing
        // switch lock, Codex has already been restored and can switch again as
        // shutdown waits for Gemini, before Codex's flag and backup are retired.
        let gemini_switch = service.lock_switch_for_app("gemini").await;
        let shutdown = service.stop_with_restore();
        tokio::pin!(shutdown);
        assert!(futures::poll!(shutdown.as_mut()).is_pending());

        let codex_switch = service.lock_switch_for_app("codex");
        tokio::pin!(codex_switch);
        assert!(futures::poll!(codex_switch.as_mut()).is_pending());
        assert_eq!(service.read_codex_live().unwrap(), live_before_stop);

        drop(gemini_switch);
        shutdown.await.expect("restore Codex and retire its backup");
        let _codex_switch = codex_switch.await;
        let restored = service.read_codex_live().expect("read the restored config");
        let config = restored["config"]
            .as_str()
            .expect("restored TOML")
            .parse::<DocumentMut>()
            .expect("parse restored TOML");
        assert_eq!(config["model"].as_str(), Some("native-model"));
        assert_eq!(restored["auth"], original["auth"]);
        assert!(!db.get_proxy_config_for_app("codex").await.unwrap().enabled);
        assert!(db.get_live_backup("codex").await.unwrap().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn stop_and_restore_preserves_healthy_disabled_codex_with_stale_backup() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        let stale_codex = json!({ "auth": {}, "config": "model = \"stale\"\n" });
        let current_codex = json!({
            "auth": { "OPENAI_API_KEY": "native-test-key" },
            "config": "model = \"current\"\n",
        });
        service
            .write_codex_live_verbatim(&current_codex)
            .expect("seed healthy Codex live config");
        let codex_before = service
            .read_codex_live()
            .expect("read current Codex config");
        db.save_live_backup("codex", &stale_codex.to_string())
            .await
            .expect("save stale Codex backup");

        let original_claude = json!({ "env": { "ANTHROPIC_MODEL": "original" } });
        let current_claude = json!({ "env": { "ANTHROPIC_MODEL": "changed" } });
        service
            .write_claude_live(&current_claude)
            .expect("seed Claude live without a takeover marker");
        db.save_live_backup("claude", &original_claude.to_string())
            .await
            .expect("save original Claude config");
        db.set_proxy_takeover_enabled("claude", true)
            .expect("mark Claude takeover enabled");

        service.stop_with_restore().await.expect("stop and restore");

        assert_eq!(service.read_codex_live().unwrap(), codex_before);
        assert_eq!(service.read_claude_live().unwrap(), original_claude);
        for app in ["codex", "claude"] {
            assert!(db.get_live_backup(app).await.unwrap().is_none());
            assert!(!db.try_get_proxy_flags_sync(app).unwrap().0);
        }
    }

    #[tokio::test]
    #[serial]
    async fn stop_and_restore_keeps_live_and_backup_when_takeover_flag_is_unreadable() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        let stale_codex = json!({ "auth": {}, "config": "model = \"stale\"\n" }).to_string();
        let current_codex = json!({ "auth": {}, "config": "model = \"current\"\n" });
        service
            .write_codex_live_verbatim(&current_codex)
            .expect("seed healthy Codex live config");
        let codex_before = service
            .read_codex_live()
            .expect("read current Codex config");
        db.save_live_backup("codex", &stale_codex)
            .await
            .expect("save stale Codex backup");
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE proxy_config SET enabled = 'invalid' WHERE app_type = 'codex'",
                [],
            )
            .expect("make the Codex flag unreadable");

        let error = service
            .stop_with_restore()
            .await
            .expect_err("ownership read fails");
        assert!(error.contains("读取 codex 接管状态失败"), "{error}");
        assert_eq!(service.read_codex_live().unwrap(), codex_before);
        let backup = db.get_live_backup("codex").await.unwrap().unwrap();
        assert_eq!(backup.original_config, stale_codex);
    }

    #[tokio::test]
    async fn listener_config_update_waits_for_codex_switch() {
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        let old_config = db.get_proxy_config().await.expect("read listener config");
        let mut new_config = old_config.clone();
        new_config.listen_port = 0;

        let switch = service.lock_switch_for_app("codex").await;
        let update = service.update_config(&new_config);
        tokio::pin!(update);
        assert!(futures::poll!(update.as_mut()).is_pending());
        assert_eq!(
            db.get_proxy_config().await.unwrap().listen_port,
            old_config.listen_port
        );
        drop(switch);

        update.await.expect("update listener settings");
        assert_eq!(db.get_proxy_config().await.unwrap().listen_port, 0);
    }

    #[tokio::test]
    #[serial]
    async fn configured_listener_recovery_rechecks_enabled_after_waiting_for_switch() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        use_ephemeral_proxy_port(&db).await;
        db.set_proxy_takeover_enabled("codex", true)
            .expect("mark takeover enabled");

        let switch = service.lock_switch_for_app("codex").await;
        let recovery = service.restore_configured_proxy_listener();
        tokio::pin!(recovery);
        assert!(futures::poll!(recovery.as_mut()).is_pending());
        db.set_proxy_takeover_enabled("codex", false)
            .expect("simulate takeover being stopped under the switch lock");
        drop(switch);

        assert!(recovery.await.expect("check current takeover").is_none());
        assert!(!service.is_running().await);
    }

    #[tokio::test]
    #[serial]
    async fn startup_restore_rechecks_enabled_after_waiting_for_switch() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        use_ephemeral_proxy_port(&db).await;
        db.set_proxy_takeover_enabled("codex", true)
            .expect("seed persisted startup intent");

        let switch = service.lock_switch_for_app("codex").await;
        let startup = service.restore_takeover_at_startup("codex");
        tokio::pin!(startup);
        assert!(futures::poll!(startup.as_mut()).is_pending());
        db.set_proxy_takeover_enabled("codex", false)
            .expect("clear takeover under the switch lock");
        drop(switch);

        assert!(!startup.await.expect("check the current startup intent"));
        assert!(!service.is_running().await);
        assert!(service.pending_takeover_restore.lock().await.is_none());
    }

    #[tokio::test]
    #[serial]
    async fn pending_listener_retry_rechecks_cancellation_after_waiting_for_switch() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().expect("initialize database"));
        let service = ProxyService::new(db.clone());
        use_ephemeral_proxy_port(&db).await;
        service
            .schedule_pending_takeover_restore("codex", PENDING_TAKEOVER_RESTORE_WINDOW)
            .await;

        let switch = service.lock_switch_for_app("codex").await;
        let retry = service.retry_pending_takeover_restore();
        tokio::pin!(retry);
        assert!(futures::poll!(retry.as_mut()).is_pending());
        assert_eq!(
            service.clear_pending_takeover_restore().await.as_deref(),
            Some("codex")
        );
        drop(switch);

        retry.await;
        assert!(!service.is_running().await);
        assert!(!db.get_proxy_config_for_app("codex").await.unwrap().enabled);
    }

    #[test]
    fn configured_listener_recovery_prefers_codex_and_skips_when_no_takeover_is_active() {
        let no_takeover = ProxyTakeoverStatus::default();
        assert_eq!(configured_listener_recovery_app(&no_takeover), None);

        let mut multiple_takeovers = ProxyTakeoverStatus {
            claude: true,
            codex: true,
            gemini: true,
            grokbuild: true,
            opencode: false,
            openclaw: false,
        };
        assert_eq!(
            configured_listener_recovery_app(&multiple_takeovers),
            Some(AppType::Codex)
        );

        multiple_takeovers.codex = false;
        assert_eq!(
            configured_listener_recovery_app(&multiple_takeovers),
            Some(AppType::Claude)
        );
    }

    #[test]
    fn forced_port_recovery_accepts_only_the_same_verified_executable() {
        let current = crate::process_identity::ProcessIdentity {
            pid: 200,
            executable_path: r"C:\Program Files\CCSwitchMulti\cc-switch.exe".to_string(),
            started_at_ticks: 20,
        };
        let old_listener = crate::process_identity::ProcessIdentity {
            pid: 100,
            executable_path: r"C:\Program Files\CCSwitchMulti\cc-switch.exe".to_string(),
            started_at_ticks: 10,
        };
        let foreign_listener = crate::process_identity::ProcessIdentity {
            pid: 300,
            executable_path: r"C:\Program Files\Other\server.exe".to_string(),
            started_at_ticks: 30,
        };
        let previous_ccswitch_version = crate::process_identity::ProcessIdentity {
            pid: 400,
            executable_path: r"C:\Users\sunda\AppData\Local\Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Local\CCSwitchMulti\cc-switch.exe".to_string(),
            started_at_ticks: 40,
        };

        assert_eq!(
            classify_forced_port_recovery_target(&current, &previous_ccswitch_version, true),
            ForcedPortRecoveryTarget::VerifiedPreviousInstance
        );
        assert_eq!(
            classify_forced_port_recovery_target(&current, &previous_ccswitch_version, false),
            ForcedPortRecoveryTarget::ForeignOwner
        );
        assert_eq!(
            classify_forced_port_recovery_target(&current, &old_listener, false),
            ForcedPortRecoveryTarget::VerifiedPreviousInstance
        );
        assert_eq!(
            classify_forced_port_recovery_target(&current, &foreign_listener, false),
            ForcedPortRecoveryTarget::ForeignOwner
        );
        assert_eq!(
            classify_forced_port_recovery_target(&current, &current, false),
            ForcedPortRecoveryTarget::CurrentProcess
        );
    }

    fn verified_proxy_identity_fixture() -> (Value, u16, crate::process_identity::ProcessIdentity) {
        let process = crate::process_identity::current_process_identity()
            .expect("current process identity must be queryable");
        let port = 15721;
        let payload = json!({
            "running": true,
            "port": port,
            "app": "ccswitchmulti",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": process.pid,
            "executable_identity": crate::process_identity::executable_fingerprint(&process.executable_path),
            "process_started_at_ticks": process.started_at_ticks,
            "instance_id": "fixture-instance",
            "config_scope": crate::process_identity::config_scope_fingerprint(),
            "runtime_api_version": PROXY_RUNTIME_API_VERSION,
            "listener_role": "takeover",
        });
        (payload, port, process)
    }

    #[test]
    fn previous_ccswitch_listener_status_allows_cross_version_force_release() {
        let owner = crate::process_identity::ProcessIdentity {
            pid: 100,
            executable_path:
                r"C:\Users\sunda\AppData\Local\Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Local\CCSwitchMulti\cc-switch.exe"
                    .to_string(),
            started_at_ticks: 10,
        };
        let payload = json!({
            "running": true,
            "port": 15721,
            "app": "ccswitchmulti",
            "version": "3.20.2-5",
            "pid": owner.pid,
            "executable_identity": crate::process_identity::executable_fingerprint(&owner.executable_path),
            "process_started_at_ticks": owner.started_at_ticks,
            "instance_id": "previous-instance",
            "config_scope": "fixture-scope",
            "runtime_api_version": 1,
            "listener_role": "takeover",
        });

        assert!(proxy_status_matches_previous_ccswitch_instance(
            &payload,
            15721,
            &owner,
            "fixture-scope",
        ));
        assert!(!proxy_status_matches_previous_ccswitch_instance(
            &payload,
            15721,
            &owner,
            "different-scope",
        ));

        let foreign = json!({
            "running": true,
            "port": 15721,
            "app": "other-app",
            "version": "3.20.2-5",
            "pid": owner.pid,
            "executable_identity": crate::process_identity::executable_fingerprint(&owner.executable_path),
            "process_started_at_ticks": owner.started_at_ticks,
            "instance_id": "foreign-instance",
            "config_scope": "fixture-scope",
            "runtime_api_version": 1,
            "listener_role": "takeover",
        });
        assert!(!proxy_status_matches_previous_ccswitch_instance(
            &foreign,
            15721,
            &owner,
            "fixture-scope",
        ));
    }

    #[test]
    fn proxy_identity_requires_listener_pid_executable_start_time_and_scope() {
        let (payload, port, process) = verified_proxy_identity_fixture();
        let expected_config_scope = payload["config_scope"]
            .as_str()
            .expect("fixture config scope")
            .to_string();
        assert!(proxy_identity_matches_verified_process(
            &payload,
            port,
            process.pid,
            &process,
            &expected_config_scope,
        ));

        let mut reused_pid = process.clone();
        reused_pid.started_at_ticks += 1;
        assert!(!proxy_identity_matches_verified_process(
            &payload,
            port,
            process.pid,
            &reused_pid,
            &expected_config_scope,
        ));
        assert!(!proxy_identity_matches_verified_process(
            &payload,
            port,
            process.pid.saturating_add(1),
            &process,
            &expected_config_scope,
        ));

        let mut wrong_role = payload.clone();
        wrong_role["listener_role"] = Value::String("externalOpenAiApi".to_string());
        assert!(!proxy_identity_matches_verified_process(
            &wrong_role,
            port,
            process.pid,
            &process,
            &expected_config_scope,
        ));

        for field in [
            "executable_identity",
            "process_started_at_ticks",
            "instance_id",
            "config_scope",
            "runtime_api_version",
            "listener_role",
        ] {
            let mut incomplete = payload.clone();
            incomplete
                .as_object_mut()
                .expect("payload object")
                .remove(field);
            assert!(
                !proxy_identity_matches_verified_process(
                    &incomplete,
                    port,
                    process.pid,
                    &process,
                    &expected_config_scope,
                ),
                "missing {field} must fail closed"
            );
        }
    }

    async fn running_codex_base_url(service: &ProxyService) -> String {
        let status = service.get_status().await.expect("get proxy status");
        format!("http://127.0.0.1:{}/v1", status.port)
    }

    fn seed_codex_model_template() {
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            serde_json::to_string(&serde_json::json!({
                "models": [{
                    "slug": "gpt-5.5",
                    "display_name": "GPT-5.5",
                    "model_messages": { "instructions_template": "t" },
                    "additional_speed_tiers": [],
                    "context_window": 128000
                }]
            }))
            .expect("serialize models_cache"),
        )
        .expect("write models_cache.json");
    }

    #[test]
    fn managed_account_claude_takeover_uses_auth_token_placeholder() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com",
                    "ANTHROPIC_MODEL": "claude-haiku-4.5"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_eq!(
            env.get("ANTHROPIC_AUTH_TOKEN")
                .and_then(|value| value.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(
            env.get("ANTHROPIC_API_KEY").is_none(),
            "API_KEY placeholders trigger Claude Code's custom-key approval prompt (defaults to No), landing users in Not logged in"
        );
    }

    #[test]
    fn claude_5_takeover_aliases_preserve_upstream_names_and_one_m_markers() {
        let fields = ProxyService::build_claude_takeover_model_fields(&json!({
            "env": {
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "vendor-sonnet[1M]",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Vendor Sonnet",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "vendor-opus [1m]",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Vendor Opus"
            }
        }));
        let fields: std::collections::HashMap<_, _> = fields.into_iter().collect();

        assert_eq!(
            fields
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .map(String::as_str),
            Some("claude-sonnet-5[1M]")
        );
        assert_eq!(
            fields
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME")
                .map(String::as_str),
            Some("Vendor Sonnet")
        );
        assert_eq!(
            fields
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .map(String::as_str),
            Some("claude-opus-5[1M]")
        );
        assert_eq!(
            fields
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL_NAME")
                .map(String::as_str),
            Some("Vendor Opus")
        );
    }

    #[test]
    fn managed_account_claude_takeover_sources_copilot_models_from_provider() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com",
                    "ANTHROPIC_MODEL": "claude-sonnet-4.6",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4.5",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "claude-sonnet-4.6",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-sonnet-4.6",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "claude-sonnet-4.6[1M]"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_API_KEY": "stale-key",
                "ANTHROPIC_MODEL": "stale-model",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "stale-haiku",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "Stale Haiku",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "stale-sonnet",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "stale-opus",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Stale Opus",
                "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_MODEL", None);
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            Some("claude-haiku-4-5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            Some("claude-haiku-4.5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            Some("claude-sonnet-5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            Some("claude-sonnet-4.6"),
        );
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL", Some("claude-opus-5"));
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            Some("claude-sonnet-4.6"),
        );
        assert_env_str(
            env,
            "CLAUDE_CODE_SUBAGENT_MODEL",
            Some("claude-sonnet-4.6[1M]"),
        );
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_removes_stale_subagent_model_when_provider_omits_it() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "provider-sonnet"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_API_KEY": "stale-key",
                "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "CLAUDE_CODE_SUBAGENT_MODEL", None);
    }

    #[test]
    fn managed_account_claude_takeover_sources_codex_models_from_provider() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex",
                    "ANTHROPIC_MODEL": "gpt-5.4",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "gpt-5.4-mini",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "gpt-5.4",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "gpt-5.4"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_AUTH_TOKEN": "stale-token",
                "ANTHROPIC_MODEL": "stale-model",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "stale-haiku",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "Stale Haiku",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "stale-sonnet",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "stale-opus",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Stale Opus"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_MODEL", None);
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            Some("claude-haiku-4-5"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            Some("gpt-5.4-mini"),
        );
        assert_env_str(
            env,
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            Some("claude-sonnet-5"),
        );
        assert_env_str(env, "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME", Some("gpt-5.4"));
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL", Some("claude-opus-5"));
        assert_env_str(env, "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME", Some("gpt-5.4"));
        // Codex 系只保留 AUTH_TOKEN；双键会触发 Claude Code 告警（#4919）
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    #[test]
    fn managed_account_claude_takeover_codex_injects_auth_token_without_preexisting_key() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        // 全新安装/热切换形态：传入的 env 没有任何 token 键。
        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    #[test]
    fn managed_account_claude_takeover_xai_keeps_one_auth_key() {
        let mut provider = Provider::with_id(
            "xai".to_string(),
            "xAI".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.x.ai/v1"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "old-token",
                "ANTHROPIC_API_KEY": "old-key",
                "OPENAI_API_KEY": "old-openai-key"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(Value::as_object)
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "OPENAI_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_codex_by_base_url_keeps_auth_token() {
        // 无 provider_type meta、仅凭 base_url 识别为受管 codex 的供应商，
        // 也必须保留 AUTH_TOKEN 占位符（与策略选择共用同一判定族）。
        let provider = Provider::with_id(
            "codex-url-only".to_string(),
            "Codex (URL only)".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        assert!(provider.uses_managed_account_auth());
        assert!(!provider.is_codex_oauth());

        let mut live_config = provider.settings_config.clone();
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
    }

    // #4919 复现场景：从第三方 Claude 供应商（live 已有 AUTH_TOKEN）切换到
    // Codex 受管供应商时，只应保留 AUTH_TOKEN 占位符，不得同时写入 API_KEY。
    #[test]
    fn managed_account_claude_takeover_codex_from_third_party_keeps_single_auth_key() {
        let mut provider = Provider::with_id(
            "codex".to_string(),
            "Codex".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://chatgpt.com/backend-api/codex"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.deepseek.com/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "sk-third-party"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_copilot_defaults_to_auth_token() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_AUTH_TOKEN": "stale-token",
                "ANTHROPIC_API_KEY": "stale-key"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        // Default Copilot takeover injects AUTH_TOKEN: the API_KEY placeholder
        // triggers Claude Code's custom-key approval prompt (defaults to
        // "No (recommended)"), which lands users in "Not logged in".
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_API_KEY", None);
    }

    #[test]
    fn managed_account_claude_takeover_copilot_honors_api_key_field_choice() {
        let mut provider = Provider::with_id(
            "copilot".to_string(),
            "GitHub Copilot".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.githubcopilot.com"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            api_key_field: Some("ANTHROPIC_API_KEY".to_string()),
            ..Default::default()
        });

        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://stale.example.com",
                "ANTHROPIC_AUTH_TOKEN": "stale-token"
            }
        });
        ProxyService::apply_claude_takeover_fields_for_provider(
            &mut live_config,
            "http://127.0.0.1:15721",
            &provider,
        );

        let env = live_config
            .get("env")
            .and_then(|value| value.as_object())
            .expect("env should exist");
        // Explicit API-key-field choice keeps the API_KEY placeholder to avoid
        // conflicting with the /login-managed key (#1049).
        assert_env_str(env, "ANTHROPIC_API_KEY", Some(PROXY_TOKEN_PLACEHOLDER));
        assert_env_str(env, "ANTHROPIC_AUTH_TOKEN", None);
    }

    #[test]
    fn normal_claude_takeover_without_token_keeps_auth_token_fallback() {
        let mut live_config = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.example.com",
                "ANTHROPIC_MODEL": "claude-haiku-4.5"
            }
        });

        ProxyService::apply_claude_takeover_fields(&mut live_config, "http://127.0.0.1:15721");

        assert_eq!(
            live_config
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
                .and_then(|value| value.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(
            live_config
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_API_KEY"))
                .is_none(),
            "non-managed providers should retain the legacy fallback behavior"
        );
    }

    #[tokio::test]
    #[serial]
    async fn disabling_takeover_updates_only_its_owned_proxy_flag() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let mut config = db
            .get_proxy_config_for_app("claude")
            .await
            .expect("read proxy settings");
        config.enabled = true;
        config.auto_failover_enabled = true;
        config.max_retries = 11;
        db.update_proxy_config_for_app(config)
            .await
            .expect("seed checkout-independent proxy settings");
        db.conn
            .lock()
            .expect("lock database")
            .execute_batch(
                "CREATE TRIGGER reject_unowned_proxy_settings_write
                 BEFORE UPDATE OF auto_failover_enabled, max_retries ON proxy_config
                 WHEN OLD.app_type = 'claude'
                 BEGIN
                    SELECT RAISE(ABORT, 'takeover must only write its own flag');
                 END;",
            )
            .expect("install proxy settings write guard");

        service
            .disable_takeover_for_app_sync(&AppType::Claude)
            .expect("disable takeover");

        let saved = db
            .get_proxy_config_for_app("claude")
            .await
            .expect("read saved settings");
        assert!(!saved.enabled);
        assert!(saved.auto_failover_enabled);
        assert_eq!(saved.max_retries, 11);
    }

    #[tokio::test]
    #[serial]
    async fn start_with_takeover_ephemeral_port_writes_actual_live_url() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "provider-key",
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set db current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("p1"))
            .expect("set local current provider");
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_API_KEY": "live-key",
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
                }
            }))
            .expect("seed claude live config");

        let info = service
            .start_with_takeover()
            .await
            .expect("start proxy with takeover");
        assert_ne!(info.port, 0, "OS should assign a concrete port");

        let stored_config = db.get_proxy_config().await.expect("read proxy config");
        assert_eq!(
            stored_config.listen_port, info.port,
            "resolved dynamic port should be persisted for DB-only proxy URL paths"
        );

        let live = service.read_claude_live().expect("read taken-over live");
        let base_url = live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(|value| value.as_str())
            .expect("taken-over base url");
        assert_eq!(base_url, format!("http://127.0.0.1:{}", info.port));
        assert!(
            !base_url.contains(":0"),
            "takeover must never write an unresolved :0 port"
        );

        service
            .stop_with_restore()
            .await
            .expect("stop proxy and restore live config");
    }

    #[test]
    #[serial]
    fn codex_custom_provider_live_write_preserves_oauth_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5-codex"
"#,
            ),
        )
        .expect("seed live OAuth auth");

        let mut provider = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        let takeover_settings = json!({
            "auth": {
                "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
            },
            "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#
        });

        service
            .write_codex_live_for_provider(&takeover_settings, Some(&provider))
            .expect("write provider-driven Codex live config");

        let live_auth: Value =
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "third-party Codex proxy writes must not overwrite ChatGPT OAuth login state"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains("experimental_bearer_token"),
            "proxy placeholder should move into config.toml instead of auth.json"
        );
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "live config should carry the proxy placeholder token"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_oauth_auth_json_when_preserve_enabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());
        db.save_provider("codex", &provider)
            .expect("save DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "Codex takeover should not overwrite ChatGPT OAuth auth when preservation is enabled"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "takeover placeholder should move into config.toml"
        );
        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "Codex takeover detection should recognize config.toml placeholders"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_oauth_auth_json_even_when_provider_category_is_official() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "Codex takeover must not rewrite auth.json when preservation is enabled, even if provider category is stale or misclassified"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "takeover placeholder should move into config.toml"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_hot_switches_between_builtin_official_and_third_party() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        // Exercise the default setting: takeover itself must now preserve native
        // auth regardless of the legacy compatibility toggle.
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some("model = \"gpt-5.4\"\n"))
            .expect("seed official live config");

        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "model = \"gpt-5.4\"\n" }),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official)
            .expect("save official provider");

        let mut third_party = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "rightcode-key" },
                "config": r#"model_provider = "rightcode"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        third_party.category = Some("custom".to_string());
        db.save_provider("codex", &third_party)
            .expect("save third-party provider");
        db.set_current_provider("codex", "codex-official")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("codex-official"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable official takeover");

        let read_auth = || -> Value {
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth")
        };
        assert_eq!(read_auth(), oauth_auth);
        let official_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read official takeover config");
        assert!(crate::codex_config::codex_config_has_official_proxy_route(
            &official_live
        ));
        let official_doc =
            toml::from_str::<toml::Value>(&official_live).expect("parse official takeover config");
        let official_base_url = official_doc
            .get("openai_base_url")
            .and_then(toml::Value::as_str)
            .expect("built-in openai route base URL");
        assert!(
            official_base_url.starts_with("http://127.0.0.1:")
                && official_base_url.ends_with("/v1"),
            "default official takeover uses Codex's built-in openai bucket: {official_base_url}"
        );
        assert!(!official_live.contains(PROXY_TOKEN_PLACEHOLDER));

        service
            .hot_switch_provider("codex", "rightcode")
            .await
            .expect("switch to third-party provider");
        assert_eq!(
            read_auth(),
            oauth_auth,
            "third-party route must preserve OAuth"
        );
        let third_party_live =
            std::fs::read_to_string(crate::codex_config::get_codex_config_path())
                .expect("read third-party takeover config");
        assert!(third_party_live.contains(PROXY_TOKEN_PLACEHOLDER));
        assert!(!crate::codex_config::codex_config_has_official_proxy_route(
            &third_party_live
        ));

        service
            .hot_switch_provider("codex", "codex-official")
            .await
            .expect("switch back to official provider");
        assert_eq!(
            read_auth(),
            oauth_auth,
            "official switch must reuse native OAuth"
        );
        let official_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored official takeover config");
        assert!(crate::codex_config::codex_config_has_official_proxy_route(
            &official_live
        ));
        assert!(!official_live.contains(PROXY_TOKEN_PLACEHOLDER));

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable takeover");
        assert_eq!(read_auth(), oauth_auth);
    }

    #[test]
    fn codex_takeover_backup_preserves_api_key_login_material() {
        let mut target = json!({ "auth": {}, "config": "" });
        let existing = json!({
            "auth": { "OPENAI_API_KEY": "sk-real" },
            "config": "model = \"gpt-5.4\"\n"
        });

        ProxyService::preserve_codex_auth_in_backup(&mut target, &existing, true)
            .expect("preserve API-key auth");
        assert_eq!(target["auth"]["OPENAI_API_KEY"], "sk-real");
    }

    #[tokio::test]
    #[serial]
    async fn codex_backup_rebuild_uses_live_auth_when_backup_is_missing() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "sk-real" }),
            Some("model = \"gpt-5.4\"\n"),
        )
        .expect("seed live auth");
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());

        service
            .update_live_backup_from_provider_inner("codex", &official)
            .await
            .expect("rebuild backup");
        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .expect("backup exists");
        let value: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert_eq!(value["auth"]["OPENAI_API_KEY"], "sk-real");
    }

    #[test]
    #[serial]
    fn codex_empty_restore_snapshot_does_not_delete_existing_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let auth = json!({ "OPENAI_API_KEY": "sk-real" });
        crate::codex_config::write_codex_live_atomic(&auth, Some("model = \"gpt-5.4\"\n"))
            .expect("seed auth");

        service
            .write_codex_live_verbatim(&json!({
                "auth": {},
                "config": "model = \"gpt-5.4-mini\"\n"
            }))
            .expect("restore empty snapshot");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read auth");
        assert_eq!(live_auth, auth);
    }

    #[test]
    fn upstream_v3202_malformed_token_containers_are_not_openai_accounts() {
        assert!(!ProxyService::codex_auth_has_openai_account(
            &json!({"tokens":{"access_token":{"junk":1}}})
        ));
        assert!(!ProxyService::codex_auth_has_openai_account(
            &json!({"personal_access_token":["invalid"]})
        ));
    }

    #[test]
    #[serial]
    fn upstream_v3202_takeover_auth_stamp_preserves_store_and_identity_boundaries() {
        let cases = [
            ("file", None, false),
            (
                "file",
                Some(json!({"auth_mode":"chatgpt", "tokens":{"access_token":"fixture-token"}})),
                true,
            ),
            (
                "file",
                Some(json!({"OPENAI_API_KEY":"PROXY_MANAGED"})),
                false,
            ),
            (
                "file",
                Some(json!({"bedrock_api_key":"fixture-bedrock", "OPENAI_API_KEY":"stale-key"})),
                false,
            ),
            (
                "ephemeral",
                Some(json!({"OPENAI_API_KEY":"fixture-key"})),
                false,
            ),
            ("keyring", None, true),
            ("auto", None, true),
            (
                "file",
                Some(json!({"auth_mode":"chatgpt", "last_refresh":"metadata-only"})),
                false,
            ),
            (
                "file",
                Some(json!({"auth_mode":"bedrockAccessKeys", "OPENAI_API_KEY":"stale-key"})),
                false,
            ),
            (
                "file",
                Some(json!({"auth_mode":"headers", "OPENAI_API_KEY":"stale-key"})),
                false,
            ),
            (
                "file",
                Some(
                    json!({"auth_mode":"apikey", "OPENAI_API_KEY":"fixture-key", "bedrock_api_key":"ignored"}),
                ),
                true,
            ),
            (
                "file",
                Some(json!({"personal_access_token":"fixture-pat", "bedrock_api_key":"ignored"})),
                true,
            ),
            (
                "file",
                Some(
                    json!({"auth_mode":"agentIdentity", "agent_identity":{"credential":"fixture"}}),
                ),
                true,
            ),
            (
                "file",
                Some(json!({"personal_access_token":"", "OPENAI_API_KEY":"stale-key"})),
                false,
            ),
        ];
        for (store, auth, expected) in cases {
            let _home = TempHome::new();
            crate::settings::reload_settings().unwrap();
            let service = ProxyService::new(Arc::new(Database::memory().unwrap()));
            if let Some(auth) = &auth {
                write_json_file(&crate::codex_config::get_codex_auth_path(), auth).unwrap();
            }
            let mut provider = Provider::with_id(
                "test-third-party".to_string(),
                "Test third party".to_string(),
                json!({
                    "auth": {"OPENAI_API_KEY": "fixture-key"},
                    "config": format!("cli_auth_credentials_store = \"{store}\"\nmodel_provider = \"custom\"\nmodel = \"test-model\"\n[model_providers.custom]\nname = \"Test\"\nbase_url = \"https://example.test/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n")
                }),
                None,
            );
            provider.category = Some("custom".to_string());
            let mut config = provider.settings_config.clone();
            ProxyService::apply_codex_takeover_fields_for_provider(
                &mut config,
                "http://127.0.0.1:15721/v1",
                &provider,
                None,
                false,
            )
            .unwrap();
            service
                .write_codex_takeover_live_for_provider(&config, Some(&provider))
                .unwrap();
            let text =
                std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
            let doc: toml::Value = text.parse().unwrap();
            let id = doc["model_provider"].as_str().unwrap();
            assert_eq!(
                doc["model_providers"][id]["requires_openai_auth"].as_bool(),
                Some(expected),
                "{store}: {auth:?}"
            );
            let after: Option<Value> =
                read_json_file(&crate::codex_config::get_codex_auth_path()).ok();
            assert_eq!(after, auth, "takeover must never mutate login material");
        }
    }

    #[test]
    #[serial]
    fn official_takeover_keeps_per_model_context_without_global_override_or_auth_changes() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let service = ProxyService::new(Arc::new(Database::memory().unwrap()));
        let login = json!({"auth_mode":"chatgpt", "tokens":{"access_token":"<redacted>"}});
        write_json_file(&crate::codex_config::get_codex_auth_path(), &login).unwrap();
        let mut provider = Provider::with_id(
            "official-context".into(),
            "Official".into(),
            json!({
                "config":"model = \"context-long\"\nmodel_context_window = 272000\nmodel_auto_compact_token_limit = 244800\n[mcp_servers.user]\ncommand = \"keep\"\n",
                "modelCatalog":{"models":[
                    {"model":"context-long","contextWindow":872000},
                    {"model":"context-small","contextWindow":128000}
                ]}
            }),
            None,
        );
        provider.category = Some("official".into());
        let before = provider.settings_config.clone();
        let mut config = before.clone();
        config["auth"] = json!({"OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER});
        service
            .write_codex_takeover_live_for_provider(&config, Some(&provider))
            .unwrap();
        let text = std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
        let doc: toml::Value = text.parse().unwrap();
        assert!(doc.get("model_context_window").is_none());
        assert!(doc.get("model_auto_compact_token_limit").is_none());
        assert_eq!(doc["mcp_servers"]["user"]["command"].as_str(), Some("keep"));
        let catalog: Value = read_json_file(std::path::Path::new(
            doc["model_catalog_json"].as_str().unwrap(),
        ))
        .unwrap();
        assert_eq!(catalog["models"][0]["context_window"], 872000);
        assert_eq!(catalog["models"][1]["context_window"], 128000);
        let after: Value = read_json_file(&crate::codex_config::get_codex_auth_path()).unwrap();
        assert_eq!(after, login);
        assert_eq!(provider.settings_config, before);
    }

    #[test]
    #[serial]
    fn codex_takeover_uses_the_managed_provider_catalog_profile() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let service = ProxyService::new(Arc::new(Database::memory().unwrap()));
        let settings = json!({
            "auth": {"OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER},
            "config": concat!(
                "model_provider = \"openai\"\nmodel = \"fixture-model\"\n",
                "[model_providers.openai]\n",
                "name = \"Legacy proxy\"\nbase_url = \"http://127.0.0.1:15721/v1\"\n",
                "wire_api = \"responses\"\nexperimental_bearer_token = \"PROXY_MANAGED\"\n"
            ),
            "modelCatalog": {"models": [{"model": "fixture-model"}]}
        });
        let mut provider = Provider::with_id(
            "managed".into(),
            "Managed provider".into(),
            settings.clone(),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".into()),
            api_format: Some("anthropic".into()),
            ..Default::default()
        });

        service
            .write_codex_takeover_live_for_provider(&settings, Some(&provider))
            .unwrap();

        let written = crate::codex_config::read_codex_config_text().unwrap();
        let config: toml::Value = written.parse().unwrap();
        assert_eq!(config["model_provider"].as_str(), Some("cc-switch"));
        assert_eq!(config["web_search"].as_str(), Some("live"));
        let catalog = crate::codex_config::read_codex_model_catalog_snapshot(&written)
            .expect("catalog must match the migrated provider")
            .expect("projected catalog");
        assert_eq!(catalog["models"][0]["slug"], "fixture-model");
    }

    #[test]
    #[serial]
    fn upstream_v3202_auth_stamp_never_replaces_router_or_official_facades() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let config = "model_provider = \"custom\"\n[model_providers.custom]\nrequires_openai_auth = true\nexperimental_bearer_token = \"PROXY_MANAGED\"\n";
        let mut provider = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({"codexRouting":{"enabled":true,"routes":[{}]}}),
            None,
        );
        assert_eq!(
            ProxyService::align_codex_takeover_login(config, Some(&provider)).unwrap(),
            config
        );
        provider.settings_config = json!({});
        provider.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string();
        provider.category = Some("official".to_string());
        assert_eq!(
            ProxyService::align_codex_takeover_login(config, Some(&provider)).unwrap(),
            config
        );
        let router_config = config.replace("custom", "codex_model_router_v2");
        assert_eq!(
            ProxyService::align_codex_takeover_login(&router_config, None).unwrap(),
            router_config
        );
        provider.id = "managed-account".to_string();
        provider.category = Some("custom".to_string());
        provider.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            ..Default::default()
        });
        assert_eq!(
            ProxyService::align_codex_takeover_login(config, Some(&provider)).unwrap(),
            config
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_multirouter_manual_refresh_repairs_drift_without_public_snapshot() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload isolated settings");
        let db = Arc::new(Database::memory().expect("memory database"));
        let service = ProxyService::new(db.clone());
        let mut source = Provider::with_id(
            "worker-source".into(),
            "Worker Source".into(),
            json!({"modelCatalog": {"models": [{
                "model": "worker", "contextWindow": 262144
            }]}}),
            None,
        );
        source.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".into()),
            ..Default::default()
        });
        db.save_provider("codex", &source).unwrap();
        let live = "model_provider = \"codex_model_router_v2\"\nmodel = \"worker\"\n\
                    [model_providers.codex_model_router_v2]\n\
                    base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n";
        crate::codex_config::write_codex_live_config_atomic(Some(live)).unwrap();
        let cache_path = crate::codex_config::get_codex_models_cache_path();
        let mut proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("read Codex takeover config");
        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config)
            .await
            .expect("enable Codex takeover");
        let mut router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({
                "auth": {"OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER},
                "config": live,
                "codexRouting": {
                    "schemaVersion": 2, "enabled": true, "defaultRouteId": "worker",
                    "routes": [{
                        "id": "worker", "enabled": true, "targetProviderId": "worker-source",
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        );
        for api_format in [
            None,
            Some("openai_chat"),
            Some("anthropic"),
            Some("openai_responses"),
        ] {
            router.meta = api_format.map(|format| ProviderMeta {
                api_format: Some(format.into()),
                ..Default::default()
            });
            db.save_provider("codex", &router).unwrap();
            db.set_current_provider("codex", &router.id).unwrap();
            let artifact =
                crate::codex_multirouter::projection::build_projection_artifact(&db, &router.id)
                    .unwrap();
            let manual = ensure_codex_multirouter_projection(&db, &router.id, true)
                .expect("initial catalog projection");
            assert_eq!(
                manual.state,
                crate::codex_multirouter::projection::ProjectionState::Ready
            );

            if api_format.is_none() {
                assert!(!cache_path.exists(), "first publish needs no client cache");
                write_json_file(
                    &cache_path,
                    &json!({"client_version": "0.140.0", "etag": "official-cache", "models": []}),
                )
                .expect("simulate Codex writing its first versioned cache");
            } else {
                write_json_file(
                    &crate::codex_config::get_codex_model_catalog_path(),
                    &json!({"models": []}),
                )
                .expect("seed drift in the managed catalog");
            }
            let drifted =
                crate::codex_multirouter::projection::inspect_codex_multirouter_projection(
                    &db, &router.id,
                )
                .expect("inspect the drifted projection");
            assert_eq!(
                drifted.last_error_code.as_deref(),
                Some("projection_live_drift")
            );

            let external_edit = format!(
                "\n[mcp_servers.external_{}]\ncommand = \"keep\"\n",
                api_format.unwrap_or("default")
            );
            let concurrent_live =
                crate::codex_config::read_codex_config_text().unwrap() + &external_edit;
            crate::codex_config::set_test_codex_reconcile_mutations(vec![
                concurrent_live.into_bytes()
            ]);
            let publications = crate::codex_config::codex_catalog_publication_count();
            let provider_reads = Database::codex_provider_list_read_count();
            let (classifications, reasoning_derivations) =
                crate::codex_config::codex_projection_input_work_counts();
            let refresh = crate::commands::complete_official_catalog_refresh(
                &service,
                crate::services::codex_oauth_models::OfficialCatalogRefreshResult {
                    source: "unavailable".to_string(),
                    fetched_at: None,
                    model_count: 0,
                    used_stale_cache: false,
                    refresh_error: Some("upstream unavailable".to_string()),
                    publication: None,
                },
                Some(&router.id),
            )
            .await;
            assert_eq!(
                Database::codex_provider_list_read_count() - provider_reads,
                1
            );
            assert_eq!(
                crate::codex_config::codex_projection_input_work_counts(),
                (classifications + 1, reasoning_derivations + 1),
                "read-back and publication must share their projection inputs"
            );
            let response =
                serde_json::to_value(refresh).expect("serialize manual refresh response");
            assert_eq!(response["source"], "unavailable");
            assert_eq!(response["refreshError"], "upstream unavailable");
            assert_eq!(response["projectionApplied"], true);
            assert!(response["projectionError"].is_null());
            assert!(response["projectionReason"].is_null());
            assert_eq!(response["projectionStatus"]["state"], "ready");
            assert_eq!(response["projectionStatus"]["routerProviderId"], router.id);
            assert_eq!(
                crate::codex_config::codex_catalog_publication_count(),
                publications + 1,
                "retrying after an external edit must publish one catalog"
            );
            assert!(crate::codex_config::read_codex_config_text()
                .unwrap()
                .contains(external_edit.trim()));

            let refreshed =
                crate::codex_multirouter::projection::inspect_codex_multirouter_projection(
                    &db, &router.id,
                )
                .expect("inspect projection after official catalog refresh");
            assert_eq!(
                refreshed.state,
                crate::codex_multirouter::projection::ProjectionState::Ready
            );

            // Keep a byte-level marker that leaves the verified catalog
            // equivalent. Another publication would remove the whitespace.
            let catalog_path = crate::codex_config::get_codex_model_catalog_path();
            let mut catalog_bytes = std::fs::read(&catalog_path).expect("read repaired catalog");
            catalog_bytes.extend_from_slice(b"\n  \n");
            std::fs::write(&catalog_path, &catalog_bytes).expect("mark unchanged catalog");
            let provider_reads = Database::codex_provider_list_read_count();
            let (classifications, reasoning_derivations) =
                crate::codex_config::codex_projection_input_work_counts();
            let automatic = service
                .reconcile_official_codex_catalog_projection(None, None)
                .await
                .expect("automatic reconciliation after manual refresh")
                .expect("V2 projection status");
            assert_eq!(
                Database::codex_provider_list_read_count() - provider_reads,
                1
            );
            assert_eq!(
                crate::codex_config::codex_projection_input_work_counts(),
                (classifications + 1, reasoning_derivations + 1)
            );
            assert_eq!(
                serde_json::to_value(&automatic).unwrap(),
                response["projectionStatus"]
            );
            assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_bytes);

            // The live files can already be current after takeover, even
            // when the saved projection receipt is absent or unreadable.
            let key = format!("codex_multirouter_projection:{}", router.id);
            for receipt in [None, Some("{bad-json")] {
                match receipt {
                    Some(receipt) => db.set_setting(&key, receipt).expect("corrupt the receipt"),
                    None => db.delete_setting(&key).expect("remove the receipt"),
                }
                let publications = crate::codex_config::codex_catalog_publication_count();
                let verified = service
                    .reconcile_official_codex_catalog_projection(None, None)
                    .await
                    .expect("reconcile without a readable receipt")
                    .expect("V2 projection status");
                assert_eq!(verified.state, automatic.state);
                assert_eq!(
                    verified.dependency_fingerprint,
                    automatic.dependency_fingerprint
                );
                assert_eq!(
                    crate::codex_multirouter::projection::read_projection_status(&db, &router.id)
                        .expect("read the recovered receipt"),
                    Some(verified)
                );
                assert_eq!(
                    crate::codex_config::codex_catalog_publication_count(),
                    publications
                );
                assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_bytes);
            }

            for _ in 0..3 {
                service
                    .write_codex_takeover_live_for_provider(&router.settings_config, Some(&router))
                    .expect("normal takeover rewrite");
                let readback =
                    crate::codex_config::read_back_codex_multirouter_projection_for_database(
                        &db, &artifact,
                    )
                    .expect("inspect after takeover rewrite");
                assert!(
                    readback.catalog_verified
                        && readback.config_verified
                        && readback.cache_verified
                        && readback.agent_files_verified,
                    "router metadata {api_format:?} must not undo resync: {readback:?}"
                );
                let status =
                    crate::codex_multirouter::projection::inspect_codex_multirouter_projection(
                        &db, &router.id,
                    )
                    .expect("inspect the active router status");
                assert_eq!(
                    status.state,
                    crate::codex_multirouter::projection::ProjectionState::Ready
                );
                assert!(status.last_error_code.is_none());
            }
        }

        let mut inactive = router.clone();
        inactive.id = "inactive-router".into();
        db.save_provider("codex", &inactive).unwrap();
        let unchanged = OfficialCatalogPublication::new(false);
        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(Some(&inactive.id), Some(&unchanged))
                .await
                .unwrap_err(),
            "requested_router_not_active"
        );

        // The active Router can change while the workspace waits for the public
        // fetch. Apply a changed snapshot to the live owner outside takeover.
        let mut proxy_config = db.get_proxy_config_for_app("codex").await.unwrap();
        proxy_config.enabled = false;
        db.update_proxy_config_for_app(proxy_config.clone())
            .await
            .unwrap();
        let models = [json!({"slug": "public-refresh-regression", "context_window": 262144})];
        let (changed, _) = crate::codex_config::store_codex_public_official_models_cache(&models)
            .expect("commit a changed public catalog");
        assert!(changed);
        let publication = Arc::new(OfficialCatalogPublication::new(changed));
        write_json_file(
            &cache_path,
            &json!({"client_version": "0.140.0", "etag": "official-cache", "models": []}),
        )
        .expect("simulate Codex replacing the live cache");
        let publications = crate::codex_config::codex_catalog_publication_count();
        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(None, Some(&publication))
                .await
                .unwrap_err(),
            "takeover_not_active"
        );
        let refresh = crate::commands::complete_official_catalog_refresh(
            &service,
            crate::services::codex_oauth_models::OfficialCatalogRefreshResult {
                source: "openai_codex_models_json".to_string(),
                fetched_at: None,
                model_count: models.len(),
                used_stale_cache: false,
                refresh_error: None,
                publication: Some(publication.clone()),
            },
            Some(&inactive.id),
        )
        .await;
        let response = serde_json::to_value(refresh).unwrap();
        assert_eq!(response["projectionApplied"], true);
        assert_eq!(response["projectionStatus"]["routerProviderId"], router.id);
        assert_eq!(response["projectionStatus"]["state"], "ready");
        assert_eq!(
            crate::codex_config::codex_catalog_publication_count(),
            publications + 1
        );

        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config).await.unwrap();
        let owned_config = crate::codex_config::read_codex_config_text().unwrap();
        let user_catalog_path =
            crate::codex_config::get_codex_config_dir().join("user-models.json");
        let user_catalog = json!({"models": [{"slug": "user-owned"}]});
        write_json_file(&user_catalog_path, &user_catalog).unwrap();
        let external_catalog_config = format!("model_catalog_json = \"user-models.json\"\n{live}");
        crate::codex_config::write_codex_live_config_atomic(Some(&external_catalog_config))
            .expect("switch to a user-owned catalog");
        let config_path = crate::codex_config::get_codex_config_path();
        let external_config_bytes = std::fs::read(&config_path).unwrap();
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let catalog_before = std::fs::read(&catalog_path).unwrap();
        let publications = crate::codex_config::codex_catalog_publication_count();
        for (requested, publication) in [
            (None, None),
            (Some(router.id.as_str()), None),
            (Some(inactive.id.as_str()), Some(publication.as_ref())),
        ] {
            assert_eq!(
                service
                    .reconcile_official_codex_catalog_projection(requested, publication)
                    .await
                    .unwrap_err(),
                "catalog_not_cc_switch_owned"
            );
        }
        assert_eq!(std::fs::read(&config_path).unwrap(), external_config_bytes);
        assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_before);
        assert_eq!(
            crate::codex_config::codex_catalog_publication_count(),
            publications
        );
        assert_eq!(
            read_json_file::<Value>(&user_catalog_path).unwrap(),
            user_catalog
        );

        let foreign_config =
            b"model_provider = \"openai\"\nmodel_catalog_json = \"user-models.json\"\n";
        let drifted_catalog = b"{\"models\":[]}";
        std::fs::write(&catalog_path, drifted_catalog).unwrap();
        for (requested, publication) in [
            (None, None),
            (Some(router.id.as_str()), None),
            (Some(inactive.id.as_str()), Some(publication.as_ref())),
        ] {
            crate::codex_config::write_codex_live_config_atomic(Some(&owned_config)).unwrap();
            crate::codex_config::set_test_codex_reconcile_mutations(vec![foreign_config.to_vec()]);
            assert_eq!(
                service
                    .reconcile_official_codex_catalog_projection(requested, publication)
                    .await
                    .unwrap_err(),
                "provider_not_cc_switch_router"
            );
            assert_eq!(std::fs::read(&config_path).unwrap(), foreign_config);
            assert_eq!(std::fs::read(&catalog_path).unwrap(), drifted_catalog);
            assert_eq!(
                crate::codex_config::codex_catalog_publication_count(),
                publications
            );
        }

        let mut proxy_config = db.get_proxy_config_for_app("codex").await.unwrap();
        proxy_config.enabled = false;
        db.update_proxy_config_for_app(proxy_config).await.unwrap();
        crate::codex_config::write_codex_live_config_atomic(Some(live))
            .expect("simulate lost catalog pointer outside takeover");
        let config_before_repair = crate::codex_config::read_codex_config_text().unwrap();
        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(None, None)
                .await
                .unwrap_err(),
            "takeover_not_active"
        );
        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(Some(&inactive.id), None)
                .await
                .unwrap_err(),
            "requested_router_not_active"
        );
        assert_eq!(
            service
                .reconcile_official_codex_catalog_projection(Some(&inactive.id), Some(&publication))
                .await
                .unwrap_err(),
            "catalog_not_cc_switch_owned"
        );
        assert_eq!(
            crate::codex_config::read_codex_config_text().unwrap(),
            config_before_repair
        );

        let refresh = crate::commands::complete_official_catalog_refresh(
            &service,
            crate::services::codex_oauth_models::OfficialCatalogRefreshResult {
                source: "unavailable".to_string(),
                fetched_at: None,
                model_count: 0,
                used_stale_cache: false,
                refresh_error: Some("upstream unavailable".to_string()),
                publication: None,
            },
            Some(&router.id),
        )
        .await;
        let response = serde_json::to_value(refresh).unwrap();
        assert_eq!(response["projectionApplied"], true);
        assert_eq!(response["projectionStatus"]["state"], "ready");
        assert_eq!(response["projectionStatus"]["routerProviderId"], router.id);
    }

    #[tokio::test]
    #[serial]
    async fn legacy_codex_router_manual_refresh_updates_live_config_and_preserves_login() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload isolated settings");
        let db = Arc::new(Database::memory().expect("memory database"));
        let service = ProxyService::new(db.clone());
        let router = Provider::with_id(
            "legacy-router".into(),
            "Legacy Router".into(),
            json!({
                "config": "model = \"saved-default\"\n",
                "apiFormat": "anthropic",
                "modelCatalog": {"models": [{"model": "legacy-model", "contextWindow": 262144}]},
                "codexRouting": {"schemaVersion": 1, "enabled": true, "routes": [{
                    "id": "legacy-route",
                    "match": {"models": ["legacy-model"]},
                    "upstream": {"targetProviderId": "legacy-source", "auth": {"source": "provider_config"}}
                }]}
            }),
            None,
        );
        db.save_provider("codex", &router).unwrap();
        db.set_current_provider("codex", &router.id).unwrap();
        let mut proxy_config = db.get_proxy_config_for_app("codex").await.unwrap();
        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config).await.unwrap();

        let live = format!(
            r#"model_provider = "codex_model_router_v2"
model = "legacy-model"
model_catalog_json = "{}"
model_context_window = 8192
web_search = "live"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true

[mcp_servers.user]
command = "keep"
"#,
            crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME,
        );
        crate::codex_config::write_codex_live_config_atomic(Some(&live)).unwrap();
        let auth_path = crate::codex_config::get_codex_auth_path();
        write_json_file(&auth_path, &json!({"auth_mode": "chatgpt"})).unwrap();
        let login = std::fs::read(&auth_path).unwrap();
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        write_json_file(&catalog_path, &json!({"models": []})).unwrap();
        let cache_path = crate::codex_config::get_codex_models_cache_path();
        let original_cache = json!({"client_version": "0.140.0", "models": []});
        write_json_file(&cache_path, &original_cache).unwrap();

        let mut inactive_router = router.clone();
        inactive_router.id = "inactive-legacy-router".into();
        db.save_provider("codex", &inactive_router).unwrap();
        let outputs_before = legacy_codex_catalog_revisions().unwrap();
        let offline_refresh = crate::services::codex_oauth_models::OfficialCatalogRefreshResult {
            source: "unavailable".to_string(),
            fetched_at: None,
            model_count: 0,
            used_stale_cache: false,
            refresh_error: Some("upstream unavailable".to_string()),
            publication: None,
        };
        let inactive_result = crate::commands::complete_official_catalog_refresh(
            &service,
            offline_refresh.clone(),
            Some(&inactive_router.id),
        )
        .await;
        let inactive_response = serde_json::to_value(inactive_result).unwrap();
        assert_eq!(inactive_response["projectionApplied"], false);
        assert_eq!(
            inactive_response["projectionReason"],
            "requested_router_not_active"
        );
        assert_eq!(legacy_codex_catalog_revisions(), Some(outputs_before));

        let concurrent_live = live.replace("command = \"keep\"", "command = \"external\"");
        crate::codex_config::set_test_codex_reconcile_mutations(vec![concurrent_live.into_bytes()]);
        crate::codex_config::set_test_codex_reconcile_observer(
            crate::codex_multirouter::projection::assert_projection_publication_locked,
        );
        let publications = crate::codex_config::codex_catalog_publication_count();
        let result = crate::commands::complete_official_catalog_refresh(
            &service,
            offline_refresh.clone(),
            Some(&router.id),
        )
        .await;
        let response = serde_json::to_value(result).unwrap();
        assert_eq!(response["projectionApplied"], true);
        assert_eq!(
            crate::codex_config::codex_catalog_publication_count(),
            publications + 1,
            "retrying after an external edit must publish one catalog"
        );
        assert_eq!(response["refreshError"], "upstream unavailable");

        let live = crate::codex_config::read_codex_config_text().unwrap();
        let config: toml::Value = toml::from_str(&live).unwrap();
        assert!(config.get("model_context_window").is_none());
        assert_eq!(config["web_search"].as_str(), Some("disabled"));
        assert_eq!(config["model"].as_str(), Some("legacy-model"));
        assert_eq!(
            config["mcp_servers"]["user"]["command"].as_str(),
            Some("external")
        );
        let facade = &config["model_providers"]["codex_model_router_v2"];
        assert_eq!(
            facade["base_url"].as_str(),
            Some("http://127.0.0.1:15721/v1")
        );
        assert_eq!(facade["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(std::fs::read(&auth_path).unwrap(), login);
        let catalog: Value = read_json_file(&catalog_path).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "legacy-model");
        assert_eq!(catalog["models"][0]["context_window"], 262144);

        let publication = Arc::new(OfficialCatalogPublication::new(false));
        let mut proxy_config = db.get_proxy_config_for_app("codex").await.unwrap();
        proxy_config.enabled = false;
        db.update_proxy_config_for_app(proxy_config.clone())
            .await
            .unwrap();
        for requested in [None, Some(router.id.as_str())] {
            assert_eq!(
                service
                    .reconcile_official_codex_catalog_projection(requested, Some(&publication))
                    .await
                    .unwrap_err(),
                "takeover_not_active",
            );
        }

        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config).await.unwrap();
        let before = legacy_codex_catalog_revisions().unwrap();
        service
            .reconcile_official_codex_catalog_projection(None, Some(&publication))
            .await
            .unwrap();
        let published = legacy_codex_catalog_revisions().unwrap();
        assert_ne!(published, before, "the successful retry must publish");

        let refresh = crate::services::codex_oauth_models::OfficialCatalogRefreshResult {
            source: "openai_codex_models_json".to_string(),
            fetched_at: None,
            model_count: 1,
            used_stale_cache: false,
            refresh_error: None,
            publication: Some(publication.clone()),
        };
        let result = crate::commands::complete_official_catalog_refresh(
            &service,
            refresh.clone(),
            Some(&router.id),
        )
        .await;
        assert_eq!(
            serde_json::to_value(result).unwrap()["projectionApplied"],
            true
        );
        assert_eq!(
            legacy_codex_catalog_revisions(),
            Some(published),
            "the manual caller joining this fetch must reuse its confirmed publication",
        );

        write_json_file(&cache_path, &original_cache).unwrap();
        let result = crate::commands::complete_official_catalog_refresh(
            &service,
            refresh.clone(),
            Some(&router.id),
        )
        .await;
        assert_eq!(
            serde_json::to_value(result).unwrap()["projectionApplied"],
            true
        );
        let repaired_cache: Value = read_json_file(&cache_path).unwrap();
        assert_eq!(repaired_cache["models"][0]["slug"], "legacy-model");

        let role_path = crate::codex_config::get_codex_agents_dir().join("legacy-model.toml");
        let original_role = std::fs::read(&role_path).unwrap();
        std::fs::remove_file(&role_path).unwrap();
        let result = crate::commands::complete_official_catalog_refresh(
            &service,
            refresh.clone(),
            Some(&router.id),
        )
        .await;
        assert_eq!(
            serde_json::to_value(result).unwrap()["projectionApplied"],
            true
        );
        assert_eq!(std::fs::read(&role_path).unwrap(), original_role);

        std::fs::remove_file(&catalog_path).unwrap();
        let result =
            crate::commands::complete_official_catalog_refresh(&service, refresh, Some(&router.id))
                .await;
        assert_eq!(
            serde_json::to_value(result).unwrap()["projectionApplied"],
            true
        );
        let repaired: Value = read_json_file(&catalog_path).unwrap();
        assert_eq!(repaired["models"][0]["slug"], "legacy-model");

        let mut updated = router.clone();
        updated.settings_config["modelCatalog"]["models"][0]["contextWindow"] = json!(131072);
        {
            let completed = publication.completed.lock().unwrap();
            let stamp = completed.as_ref().expect("confirmed legacy publication");
            let previous_revision = db.provider_revision().unwrap();
            assert!(
                !stamp.matches_current(&db, &router.id, previous_revision, || {
                    let revisions = legacy_codex_catalog_revisions();
                    db.save_provider("codex", &updated)
                        .expect("update Provider during the live revision check");
                    revisions
                }),
                "matching file revisions must not certify an older Provider revision"
            );
        }
        service
            .reconcile_official_codex_catalog_projection(Some(&router.id), Some(&publication))
            .await
            .expect("reconcile the updated Provider");
        let repaired: Value = read_json_file(&catalog_path).unwrap();
        assert_eq!(repaired["models"][0]["context_window"], 131072);

        updated.settings_config["modelCatalog"]["models"][0]["contextWindow"] = json!(196608);
        let provider_db = db.clone();
        crate::codex_config::set_test_codex_reconcile_observer(move || {
            provider_db
                .save_provider("codex", &updated)
                .expect("update Provider during offline catalog repair");
        });
        let publications = crate::codex_config::codex_catalog_publication_count();
        let result = crate::commands::complete_official_catalog_refresh(
            &service,
            offline_refresh,
            Some(&router.id),
        )
        .await;
        let response = serde_json::to_value(result).unwrap();
        assert_eq!(response["refreshError"], "upstream unavailable");
        assert_eq!(response["projectionApplied"], true);
        assert_eq!(
            crate::codex_config::codex_catalog_publication_count(),
            publications + 1
        );
        let repaired: Value = read_json_file(&catalog_path).unwrap();
        assert_eq!(repaired["models"][0]["context_window"], 196608);
    }

    #[test]
    #[serial]
    fn codex_takeover_catalog_projection_uses_db_provider_classification_context() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let mut official = Provider::with_id(
            "official-target".to_string(),
            "Official target".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official)
            .expect("save target Provider record");

        let settings = json!({
            "auth": { "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER },
            "config": "model = \"neutral-model\"\n",
            "modelCatalog": {
                "models": [{ "model": "neutral-model", "contextWindow": 1000000 }]
            },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "subagentV2": {
                    "schemaVersion": 1,
                    "selectionPolicy": "balanced",
                    "profiles": {
                        "neutral-model": {
                            "model": "neutral-model",
                            "enabled": true,
                            "questionnaire": {
                                "taskStrengths": ["repository_exploration"],
                                "optimization": "speed",
                                "writeScope": "read_only",
                                "preference": "eligible",
                                "reasoningEffort": "auto"
                            },
                            "overrides": { "roleName": "reader" }
                        }
                    }
                },
                "routes": [{
                    "match": { "models": ["neutral-model"] },
                    "upstream": {
                        "targetProviderId": "official-target",
                        "auth": { "source": "provider_config" }
                    }
                }]
            }
        });
        let mut router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            settings.clone(),
            None,
        );
        router.category = Some("custom".to_string());

        service
            .write_codex_takeover_live_for_provider(&settings, Some(&router))
            .expect("write takeover config");
        let role = std::fs::read_to_string(
            crate::codex_config::get_codex_agents_dir().join("reader.toml"),
        )
        .expect("read generated role");
        assert!(
            role.contains("this eligible official profile has no provider bias"),
            "ordinary takeover must classify the target using current DB Provider records: {role}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_live_does_not_store_credentials_in_builtin_official_row() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &official).expect("save official");
        db.set_current_provider("codex", crate::database::CODEX_OFFICIAL_PROVIDER_ID)
            .expect("set current");
        crate::settings::set_current_provider(
            &AppType::Codex,
            Some(crate::database::CODEX_OFFICIAL_PROVIDER_ID),
        )
        .expect("set local current");
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "sk-real" }),
            Some("model = \"gpt-5.4\"\n"),
        )
        .expect("seed live auth");

        service
            .sync_live_to_provider(&AppType::Codex)
            .await
            .expect("sync live");

        let stored = db
            .get_provider_by_id(crate::database::CODEX_OFFICIAL_PROVIDER_ID, "codex")
            .expect("read official")
            .expect("official exists");
        assert_eq!(stored.settings_config["auth"], json!({}));
    }

    #[tokio::test]
    #[serial]
    async fn codex_set_takeover_for_app_preserves_oauth_auth_json_when_preserve_enabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "the public takeover command path must not rewrite auth.json when preservation is enabled"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_idempotent_takeover_refreshes_stale_owned_model_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "qwen-key" }),
            Some("model = \"qwen3.8\"\n"),
        )
        .expect("seed live Codex config");

        let provider = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "qwen-key" },
                "config": "model = \"qwen3.8\"\n",
                "modelCatalog": {
                    "models": [{ "model": "qwen3.8", "contextWindow": 262144 }]
                }
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save Qwen provider");
        db.set_current_provider("codex", "qwen")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("qwen"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");

        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let mut stale_catalog: Value =
            crate::config::read_json_file(&catalog_path).expect("read generated catalog");
        let qwen = stale_catalog["models"]
            .as_array_mut()
            .expect("models")
            .iter_mut()
            .find(|entry| entry["slug"] == "qwen3.8")
            .expect("Qwen entry");
        qwen["supports_image_detail_original"] = json!(false);
        qwen["supportsImageDetailOriginal"] = json!(false);
        crate::config::write_json_file(&catalog_path, &stale_catalog)
            .expect("seed stale generated catalog");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("reconcile existing Codex takeover");

        let refreshed: Value =
            crate::config::read_json_file(&catalog_path).expect("read refreshed catalog");
        let qwen = refreshed["models"]
            .as_array()
            .expect("models")
            .iter()
            .find(|entry| entry["slug"] == "qwen3.8")
            .expect("Qwen entry");
        assert_eq!(qwen["supports_image_detail_original"], true);
        assert_eq!(qwen["supportsImageDetailOriginal"], true);

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_rejects_deleted_fixed_account_before_starting_proxy() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({"auth": {}, "config": "model = \"gpt-5.6\"\n"}),
            None,
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
                account_id: Some("deleted-account".to_string()),
            }),
            ..Default::default()
        });
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        crate::settings::set_current_provider(&AppType::Codex, Some(&provider.id)).unwrap();
        crate::codex_config::write_codex_live_atomic(&json!({}), Some("model = \"gpt-5.6\"\n"))
            .unwrap();

        let result = service.set_takeover_for_app("codex", true).await;
        if result.is_ok() {
            service.set_takeover_for_app("codex", false).await.unwrap();
        }
        assert!(
            result
                .as_ref()
                .is_err_and(|error| error.contains("选择账号")),
            "{result:?}"
        );
        assert!(!service.is_running().await);
        assert!(db.get_live_backup("codex").await.unwrap().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn codex_startup_skips_owned_catalog_when_takeover_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        crate::codex_config::write_codex_live_atomic(
            &json!({ "OPENAI_API_KEY": "qwen-key" }),
            Some("model = \"qwen3.8\"\n"),
        )
        .expect("seed live Codex config");

        let provider = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "qwen-key" },
                "config": "model = \"qwen3.8\"\n",
                "modelCatalog": {
                    "models": [{ "model": "qwen3.8", "contextWindow": 262144 }]
                }
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save Qwen provider");
        db.set_current_provider("codex", "qwen")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("qwen"))
            .expect("set local current provider");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let mut stale_catalog: Value =
            crate::config::read_json_file(&catalog_path).expect("read generated catalog");
        let qwen = stale_catalog["models"]
            .as_array_mut()
            .expect("models")
            .iter_mut()
            .find(|entry| entry["slug"] == "qwen3.8")
            .expect("Qwen entry");
        qwen["supports_image_detail_original"] = json!(false);
        qwen["supportsImageDetailOriginal"] = json!(false);
        crate::config::write_json_file(&catalog_path, &stale_catalog)
            .expect("seed stale generated catalog");

        let switch = service.lock_switch_for_app("codex").await;
        let reconcile = service.reconcile_codex_owned_projection_on_startup();
        tokio::pin!(reconcile);
        assert!(futures::poll!(reconcile.as_mut()).is_pending());
        db.set_proxy_takeover_enabled("codex", false)
            .expect("disable takeover under the switch lock");
        drop(switch);
        assert!(!reconcile
            .await
            .expect("skip owned startup projection when takeover is disabled"));
        let refreshed: Value =
            crate::config::read_json_file(&catalog_path).expect("read refreshed catalog");
        let qwen = refreshed["models"]
            .as_array()
            .expect("models")
            .iter()
            .find(|entry| entry["slug"] == "qwen3.8")
            .expect("Qwen entry");
        assert_eq!(qwen["supports_image_detail_original"], false);
        assert_eq!(qwen["supportsImageDetailOriginal"], false);
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_current_to_live_during_takeover_preserves_oauth_auth_json() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let state = crate::store::AppState::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        state
            .proxy_service
            .set_takeover_for_app("codex", true)
            .await
            .expect("enable Codex takeover");

        crate::services::provider::ProviderService::sync_current_to_live(&state)
            .expect("sync current providers while Codex is taken over");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "post-change provider sync must not rewrite Codex auth.json during takeover"
        );

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup");
        assert_eq!(
            backup_value.get("auth"),
            Some(&oauth_auth),
            "provider-derived takeover backup should preserve official OAuth auth"
        );
        assert!(
            backup_value
                .get("config")
                .and_then(|value| value.as_str())
                .is_some_and(|config| config.contains("deepseek-key")),
            "provider token should be carried by config.toml in the restore backup"
        );

        state
            .proxy_service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        let restored_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth");
        assert_eq!(
            restored_auth, oauth_auth,
            "turning takeover off should restore the preserved official OAuth auth"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_backup_preserves_oauth_auth_even_when_setting_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "current-oauth-access",
                "refresh_token": "current-oauth-refresh"
            }
        });
        let existing_backup = json!({
            "auth": oauth_auth,
            "config": "model_provider = \"openai\"\n"
        });
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&existing_backup).expect("serialize existing backup"),
        )
        .await
        .expect("seed existing backup");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "deepseek-key" },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("custom".to_string());

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update backup from provider");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .expect("backup exists");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup");
        assert_eq!(
            backup_value.get("auth"),
            Some(&oauth_auth),
            "hot-switch backup must preserve the current OAuth auth even when the old compatibility setting is disabled"
        );
        assert!(
            backup_value
                .get("config")
                .and_then(|value| value.as_str())
                .is_some_and(|config| config.contains("deepseek-key")),
            "provider API key should move into config.toml while auth.json keeps OAuth login"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_sync_current_to_live_during_takeover_activation_keeps_proxy_live_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        state
            .proxy_service
            .backup_live_config_strict(&AppType::Codex)
            .await
            .expect("backup Codex live config");
        state
            .proxy_service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");
        assert!(
            !db.get_proxy_config_for_app("codex")
                .await
                .expect("get Codex proxy config")
                .enabled,
            "this reproduces the activation window before set_takeover_for_app marks enabled=true"
        );

        crate::services::provider::ProviderService::sync_current_to_live(&state)
            .expect("sync current providers during takeover activation");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "activation-time provider sync must not rewrite Codex OAuth auth.json"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "activation-time provider sync must keep the proxy bearer placeholder"
        );
        assert!(
            live_config.contains("http://127.0.0.1"),
            "activation-time provider sync must keep the local proxy base_url"
        );
        assert!(
            state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "Codex live config should still be detected as taken over"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_set_takeover_rebuilds_stale_enabled_state_without_overwriting_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: true,
            ..Default::default()
        })
        .expect("enable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        use_ephemeral_proxy_port(&db).await;
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let original_deepseek_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "deepseek-key"
"#;
        let stale_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(stale_live_config))
            .expect("seed stale Codex live config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("official".to_string());
        db.save_provider("codex", &provider)
            .expect("save misclassified DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": oauth_auth,
                "config": original_deepseek_config
            }))
            .expect("serialize original backup"),
        )
        .await
        .expect("seed original live backup");
        let mut proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("get Codex proxy config");
        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config)
            .await
            .expect("mark Codex takeover enabled");

        service
            .set_takeover_for_app("codex", true)
            .await
            .expect("rebuild Codex takeover");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "repairing stale takeover must restore the preserved OAuth auth from backup"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        let expected_base_url = running_codex_base_url(&service).await;
        assert!(
            live_config.contains(&expected_base_url),
            "stale enabled takeover must be rebuilt to the current proxy base_url"
        );
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "rebuilt takeover should keep the proxy bearer placeholder"
        );
        assert!(
            service
                .live_takeover_matches_current_proxy(&AppType::Codex)
                .await
                .expect("detect rebuilt Codex takeover"),
            "rebuilt Codex live config should match the active proxy address"
        );

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get Codex live backup")
            .expect("backup exists");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup");
        assert_eq!(
            backup_value.get("auth"),
            Some(&oauth_auth),
            "rebuilding stale takeover must not overwrite the original OAuth backup"
        );
        assert!(
            backup_value
                .get("config")
                .and_then(|value| value.as_str())
                .is_some_and(|config| config.contains("deepseek-key")
                    && !config.contains("http://127.0.0.1")),
            "backup should remain the restorable DeepSeek config, not the proxy config"
        );

        service
            .set_takeover_for_app("codex", false)
            .await
            .expect("disable Codex takeover");
        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[tokio::test]
    #[serial]
    async fn codex_takeover_preserves_oauth_auth_json_even_when_setting_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: false,
            ..Default::default()
        })
        .expect("disable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        let deepseek_live_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;
        crate::codex_config::write_codex_live_atomic(&oauth_auth, Some(deepseek_live_config))
            .expect("seed live OAuth auth with DeepSeek config");

        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("cn_official".to_string());
        db.save_provider("codex", &provider)
            .expect("save DeepSeek provider");
        db.set_current_provider("codex", "deepseek")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("deepseek"))
            .expect("set local current provider");

        service
            .takeover_live_config_strict(&AppType::Codex)
            .await
            .expect("take over Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "Codex takeover must preserve ChatGPT OAuth auth even when the old compatibility setting is disabled"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains("experimental_bearer_token = \"PROXY_MANAGED\""),
            "takeover should move the local proxy placeholder into config.toml instead of auth.json"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[test]
    #[serial]
    fn codex_takeover_cleanup_removes_config_placeholder_without_touching_oauth_auth() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"
"#,
            ),
        )
        .expect("seed taken-over Codex live config");

        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "config.toml placeholder should be detected before cleanup"
        );

        service
            .cleanup_codex_takeover_placeholders_in_live()
            .expect("cleanup Codex takeover placeholders");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "cleanup should preserve ChatGPT OAuth auth"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            !live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "cleanup should remove config.toml proxy bearer placeholder"
        );
        assert!(
            !live_config.contains("http://127.0.0.1:15721"),
            "cleanup should remove local proxy base_url"
        );
    }

    #[test]
    #[serial]
    fn codex_takeover_cleanup_restores_native_router_to_builtin_openai() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model = "gpt-5.6-sol"
model_provider = "codex_model_router_v2"
model_catalog_json = "cc-switch-model-catalog.json"

[model_providers.codex_model_router_v2]
name = "OpenAI"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
supports_websockets = false
http_headers = { x-cc-switch-proxy-mode = "router" }

[model_providers.custom]
name = "OpenAI"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
supports_websockets = false
http_headers = { x-cc-switch-proxy-mode = "router", x-cc-switch-history-provider-alias = "custom" }

[mcp_servers.memory]
command = "memory-server"

[projects.'C:\repo']
trust_level = "trusted"
"#,
            ),
        )
        .expect("seed native Router takeover config");

        assert!(
            service.detect_takeover_in_live_config_for_app(&AppType::Codex),
            "native Router local endpoint should be detected before cleanup"
        );

        service
            .cleanup_codex_takeover_placeholders_in_live()
            .expect("cleanup native Router takeover");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(live_auth, oauth_auth, "cleanup must preserve Desktop OAuth");

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        let parsed: toml::Value = toml::from_str(&live_config).expect("parse cleaned config");
        assert_eq!(
            parsed.get("model_provider").and_then(toml::Value::as_str),
            Some("openai"),
            "a detached CCSM Router must fall back to Codex built-in OpenAI"
        );
        assert!(parsed.get("model").is_none());
        assert!(parsed.get("model_catalog_json").is_none());
        assert!(
            parsed
                .get("model_providers")
                .and_then(|providers| providers.get("codex_model_router_v2"))
                .is_none(),
            "the detached Router table and its local-only headers must be removed together"
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|providers| providers.get("custom"))
                .is_none(),
            "the detached Router's custom history compatibility alias must be removed too"
        );
        assert_eq!(
            parsed
                .get("mcp_servers")
                .and_then(|servers| servers.get("memory"))
                .and_then(|memory| memory.get("command"))
                .and_then(toml::Value::as_str),
            Some("memory-server")
        );
        assert!(
            parsed
                .get("projects")
                .and_then(|projects| projects.get(r"C:\repo"))
                .is_some(),
            "user-owned global config must survive last-resort cleanup"
        );
    }

    #[test]
    #[serial]
    fn codex_custom_provider_live_write_preserves_oauth_auth_even_when_preserve_disabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        crate::settings::update_settings(crate::settings::AppSettings {
            preserve_codex_official_auth_on_switch: false,
            ..Default::default()
        })
        .expect("disable Codex official auth preservation");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let oauth_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "oauth-id",
                "access_token": "oauth-access"
            }
        });
        crate::codex_config::write_codex_live_atomic(
            &oauth_auth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5-codex"
"#,
            ),
        )
        .expect("seed live OAuth auth");

        let mut provider = Provider::with_id(
            "rightcode".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.category = Some("custom".to_string());
        let takeover_auth = json!({
            "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
        });
        let takeover_settings = json!({
            "auth": takeover_auth,
            "config": r#"model_provider = "rightcode"
model = "gpt-5-codex"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#
        });

        service
            .write_codex_live_for_provider(&takeover_settings, Some(&provider))
            .expect("write provider-driven Codex live config");

        let live_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read live auth");
        assert_eq!(
            live_auth, oauth_auth,
            "third-party Codex switches must not overwrite ChatGPT OAuth auth.json"
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read live config");
        assert!(
            live_config.contains("experimental_bearer_token"),
            "provider token should move into config.toml even when preservation is disabled"
        );
        assert!(
            live_config.contains(PROXY_TOKEN_PLACEHOLDER),
            "config.toml should carry the provider/proxy bearer placeholder"
        );

        crate::settings::update_settings(crate::settings::AppSettings::default())
            .expect("reset settings");
    }

    #[test]
    fn update_toml_base_url_updates_active_model_provider_base_url() {
        let input = r#"
model_provider = "any"
model = "gpt-5.1-codex"
disable_response_storage = true

[model_providers.any]
name = "any"
base_url = "https://anyrouter.top/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let new_url = "http://127.0.0.1:5000/v1";
        let output = crate::codex_config::update_codex_toml_field(input, "base_url", new_url)
            .expect("update base_url");

        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str())
            .expect("model_providers.any.base_url should exist");

        assert_eq!(base_url, new_url);
        assert!(
            parsed.get("base_url").is_none(),
            "should not write top-level base_url"
        );

        let wire_api = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("wire_api"))
            .and_then(|v| v.as_str())
            .expect("model_providers.any.wire_api should exist");
        assert_eq!(wire_api, "responses");
    }

    #[test]
    fn update_toml_base_url_uses_openai_base_url_for_builtin_openai() {
        let input = r#"
model_provider = "openai"
model = "gpt-5.5"
"#;

        let new_url = "http://127.0.0.1:5000/v1";
        let output = ProxyService::update_toml_base_url(input, new_url);

        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("openai_base_url").and_then(|v| v.as_str()),
            Some(new_url)
        );
        assert!(parsed.get("base_url").is_none());
        assert!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("openai"))
                .is_none(),
            "Codex ignores configured model_providers.openai, so proxy mode must use openai_base_url"
        );
    }

    #[test]
    fn codex_base_url_matching_checks_openai_base_url_for_builtin_openai() {
        let input = r#"
model_provider = "openai"
model = "gpt-5.5"
openai_base_url = "http://127.0.0.1:15721/v1"
"#;

        assert!(ProxyService::codex_config_has_base_url_matching(
            input,
            |url| ProxyService::proxy_urls_match(url, "http://127.0.0.1:15721/v1")
        ));
    }

    #[test]
    fn remove_local_toml_base_url_cleans_openai_base_url() {
        let input = r#"
model_provider = "openai"
model = "gpt-5.5"
openai_base_url = "http://127.0.0.1:15721/v1"
"#;

        let output = ProxyService::remove_local_toml_base_url(input);
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert!(parsed.get("openai_base_url").is_none());
        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some("openai")
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_uses_custom_local_proxy_provider() {
        let input = r#"
model_provider = "chat_only"
model = "gpt-5.1-codex"

[model_providers.chat_only]
name = "Chat Only"
base_url = "https://chat-only.example/v1"
wire_api = "chat"
"#;

        let proxy_url = "http://127.0.0.1:5000/v1";
        let output =
            ProxyService::apply_codex_proxy_toml_config_for_provider(input, proxy_url, None)
                .expect("apply proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some(proxy_url)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("wire_api"))
                .and_then(|v| v.as_str()),
            Some("responses")
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("requires_openai_auth"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("supports_websockets"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("request_max_retries"))
                .and_then(|v| v.as_integer()),
            Some(crate::codex_config::CODEX_MANAGED_REQUEST_MAX_RETRIES as i64)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("stream_max_retries"))
                .and_then(|v| v.as_integer()),
            Some(crate::codex_config::CODEX_MANAGED_STREAM_MAX_RETRIES as i64)
        );
        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("gpt-5.1-codex")
        );
        assert_eq!(
            parsed.get("openai_base_url").and_then(|v| v.as_str()),
            Some(proxy_url),
            "stale historical threads that still name the built-in openai provider must not bypass CCSM"
        );
        assert_eq!(
            parsed
                .get("features")
                .and_then(|v| v.get("respect_system_proxy"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "Codex takeover must use native system proxy resolution so loopback stays direct"
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_preserves_existing_features() {
        let input = r#"
model = "gpt-5.1-codex"
[features]
multi_agent_v2 = true
respect_system_proxy = false
"#;
        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            "http://127.0.0.1:15721/v1",
            None,
        )
        .expect("apply proxy config");
        let parsed: toml::Value = toml::from_str(&output).expect("parse output");
        assert_eq!(parsed["features"]["multi_agent_v2"].as_bool(), Some(true));
        assert_eq!(
            parsed["features"]["respect_system_proxy"].as_bool(),
            Some(true)
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_system_proxy_toggle_reconciles_the_current_takeover_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let _codex_switch = service.lock_switch_for_app("codex").await;
        let mut proxy_config = db.get_global_proxy_config().await.unwrap();
        proxy_config.codex_respect_system_proxy = true;
        db.update_global_proxy_config(proxy_config).await.unwrap();
        let auth = json!({"tokens": {"access_token": "fixture-login"}});
        let previous = "model = \"model-a\"\nexperimental_bearer_token = \"PROXY_MANAGED\"\n";
        let current = concat!(
            "model = \"model-b\"\n",
            "experimental_bearer_token = \"PROXY_MANAGED\"\n",
            "model_catalog_json = \"model-b-catalog.json\"\n",
            "[features]\nmulti_agent_v2 = true\n"
        );
        let direct = "model = \"direct\"\nmodel_catalog_json = \"user-catalog.json\"\n";
        let auth_path = crate::codex_config::get_codex_auth_path();
        crate::codex_config::write_codex_live_atomic(&auth, Some(previous)).unwrap();

        crate::codex_config::set_test_codex_reconcile_mutations(vec![current.as_bytes().to_vec()]);
        let result = service.sync_codex_system_proxy_policy_while_takeover_active();
        crate::codex_config::set_test_codex_reconcile_mutations(Vec::new());
        result.unwrap();
        let written = crate::codex_config::read_codex_config_text().unwrap();
        let written: toml::Value = written.parse().unwrap();
        assert_eq!(written["model"].as_str(), Some("model-b"));
        assert_eq!(
            written["model_catalog_json"].as_str(),
            Some("model-b-catalog.json")
        );
        assert_eq!(written["features"]["multi_agent_v2"].as_bool(), Some(true));
        assert_eq!(
            written["features"]["respect_system_proxy"].as_bool(),
            Some(true)
        );

        db.set_codex_respect_system_proxy(false).unwrap();
        crate::codex_config::set_test_codex_reconcile_mutations(vec![direct.as_bytes().to_vec()]);
        let result = service.sync_codex_system_proxy_policy_while_takeover_active();
        crate::codex_config::set_test_codex_reconcile_mutations(Vec::new());
        result.unwrap();
        assert_eq!(
            crate::codex_config::read_codex_config_text().unwrap(),
            direct
        );
        assert_eq!(read_json_file::<Value>(&auth_path).unwrap(), auth);
    }

    fn codex_multirouter_provider(auth_source: &str) -> Provider {
        Provider::with_id(
            "router".to_string(),
            "用户自定义 Router 名称".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "officialAuth": {
                        "mode": match auth_source {
                            "native_codex_auth" => "desktop_current_login",
                            "account_pool" => "account_pool",
                            _ => "managed_oauth",
                        }
                    },
                    "routes": [{
                        "id": "route",
                        "enabled": true,
                        "upstream": {
                            "auth": { "source": auth_source }
                        }
                    }]
                }
            }),
            None,
        )
    }

    #[test]
    fn codex_model_catalog_projection_keeps_provider_v2_routing_metadata_for_live_snapshot() {
        // The projection input begins with the current live OAuth/config snapshot,
        // but the catalog and V2 routing contract remain provider-owned metadata.
        let live_snapshot = json!({
            "auth": { "auth_mode": "chatgpt", "tokens": { "access_token": "live" } },
            "config": "model_provider = \"codex_model_router_v2\"\nmodel = \"gpt-5.6-sol\"\n"
        });
        let provider = Provider::with_id(
            "router".to_string(),
            "V2 Router".to_string(),
            json!({
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.6-sol", "displayName": "Sol" }]
                },
                "codexRouting": {
                    "enabled": true,
                    "subagentVersion": "v2",
                    "routes": [{ "id": "sol", "enabled": true }]
                },
                "codexRoutingProjection": {
                    "dependencyFingerprint": "provider-fingerprint-v2"
                }
            }),
            None,
        );

        let projected = ProxyService::codex_settings_for_model_catalog_projection(
            &live_snapshot,
            Some(&provider),
        );

        assert_eq!(projected.get("auth"), live_snapshot.get("auth"));
        assert_eq!(projected.get("config"), live_snapshot.get("config"));
        assert_eq!(
            projected.get("codexRouting"),
            provider.settings_config.get("codexRouting"),
            "projection must retain the provider-owned enabled V2 routing contract"
        );
        assert_eq!(
            projected.get("modelCatalog"),
            provider.settings_config.get("modelCatalog"),
            "projection must retain the provider-owned model catalog"
        );
        assert_eq!(
            projected.get("codexRoutingProjection"),
            provider.settings_config.get("codexRoutingProjection"),
            "projection must retain the Provider-derived dependency fingerprint"
        );
    }

    #[test]
    fn codex_multirouter_takeover_keeps_custom_history_bucket_loadable() {
        let provider = codex_multirouter_provider("managed_codex_oauth");
        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            "",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            None,
        )
        .expect("project router with history compatibility alias");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let providers = parsed["model_providers"]
            .as_table()
            .expect("provider tables");
        let primary = providers
            .get(crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
            .expect("primary router provider");
        let legacy_custom = providers
            .get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
            .expect("historical custom provider alias");

        assert_eq!(
            legacy_custom.get("base_url"),
            primary.get("base_url"),
            "a resumed custom-bucket task must enter the same local proxy"
        );
        assert_eq!(legacy_custom.get("wire_api"), primary.get("wire_api"));
        assert_eq!(
            legacy_custom.get("requires_openai_auth"),
            primary.get("requires_openai_auth")
        );
        assert_eq!(
            legacy_custom.get("experimental_bearer_token"),
            primary.get("experimental_bearer_token")
        );
        assert_eq!(
            legacy_custom
                .get("http_headers")
                .and_then(toml::Value::as_table)
                .and_then(|headers| headers.get("x-cc-switch-history-provider-alias"))
                .and_then(toml::Value::as_str),
            Some("custom"),
            "the compatibility alias must carry an explicit CCSM ownership marker"
        );
    }

    #[test]
    fn codex_multirouter_takeover_facade_projects_native_mixed_toml() {
        let provider = codex_multirouter_provider("native_codex_auth");
        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            r#"experimental_bearer_token = "stale-top-level"

[model_providers.codex_model_router_v2]
name = "旧 Router 名"
experimental_bearer_token = "PROXY_MANAGED"
supports_websockets = true
"#,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            None,
        )
        .expect("project native facade");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];

        assert_eq!(
            parsed["model_provider"].as_str(),
            Some(crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
        );
        assert_eq!(route["name"].as_str(), Some("OpenAI"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(route["wire_api"].as_str(), Some("responses"));
        assert_eq!(route["supports_websockets"].as_bool(), Some(false));
        assert_eq!(
            route["request_max_retries"].as_integer(),
            Some(crate::codex_config::CODEX_MANAGED_REQUEST_MAX_RETRIES as i64)
        );
        assert_eq!(
            route["stream_max_retries"].as_integer(),
            Some(crate::codex_config::CODEX_MANAGED_STREAM_MAX_RETRIES as i64)
        );
        assert_eq!(
            route["supports_standalone_web_search"].as_bool(),
            Some(true)
        );
        assert_eq!(
            route["http_headers"]["x-cc-switch-proxy-mode"].as_str(),
            Some("router")
        );
        assert!(route.get("experimental_bearer_token").is_none());
        assert!(parsed.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn codex_multirouter_takeover_facade_projects_fully_managed_toml() {
        // 回归：managed_codex_oauth 的 MultiRouter 也必须保留 OpenAI 认证门面，
        // 否则 Codex Desktop 会丢失账号、用量和退出/重新登录入口。
        let provider = codex_multirouter_provider("managed_codex_oauth");
        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            r#"[model_providers.codex_model_router_v2]
name = "OpenAI"
requires_openai_auth = true
http_headers = { x-cc-switch-proxy-mode = "router", x-user-header = "drop-with-old-table" }
"#,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            None,
        )
        .expect("project managed facade");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];

        assert_eq!(route["name"].as_str(), Some("OpenAI"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            route["supports_standalone_web_search"].as_bool(),
            Some(true)
        );
        assert_eq!(
            route["experimental_bearer_token"].as_str(),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert_eq!(
            route["request_max_retries"].as_integer(),
            Some(crate::codex_config::CODEX_MANAGED_REQUEST_MAX_RETRIES as i64)
        );
        assert_eq!(
            route["stream_max_retries"].as_integer(),
            Some(crate::codex_config::CODEX_MANAGED_STREAM_MAX_RETRIES as i64)
        );
        assert!(route.get("http_headers").is_none());
    }

    #[test]
    fn codex_multirouter_takeover_facade_uses_account_pool_desktop_membership() {
        use crate::proxy::providers::codex_oauth_auth::{
            CodexAccountPoolEntry, CodexAccountPoolPolicy, NATIVE_CODEX_ACCOUNT_ID,
        };

        let provider = codex_multirouter_provider("account_pool");
        let policy = CodexAccountPoolPolicy {
            enabled: true,
            entries: vec![CodexAccountPoolEntry {
                account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                enabled: true,
                reserve_percent: 5.0,
            }],
            desktop_account_id: None,
        };
        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            "",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            Some(&policy),
        )
        .expect("project pool facade");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];
        assert_eq!(route["name"].as_str(), Some("OpenAI"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert!(route.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn codex_multirouter_takeover_facade_preserves_legacy_effective_auth_mode() {
        let mut provider = codex_multirouter_provider("provider_config");
        provider.settings_config["codexRouting"]["routes"][0]["upstream"]
            .as_object_mut()
            .expect("upstream object")
            .remove("auth");

        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
name = "Legacy Router"
requires_openai_auth = true
experimental_bearer_token = "PROXY_MANAGED"
"#,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            None,
        )
        .expect("preserve legacy facade");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];

        assert_eq!(route["name"].as_str(), Some("用户自定义 Router 名称"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            route["experimental_bearer_token"].as_str(),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
    }

    #[test]
    fn codex_multirouter_takeover_reads_provider_owned_official_auth() {
        let mut provider = codex_multirouter_provider("provider_config");
        provider.settings_config["codexRouting"]["routes"][0]["targetProviderId"] =
            json!(crate::database::CODEX_OFFICIAL_PROVIDER_ID);
        provider.settings_config["codexRouting"]
            .as_object_mut()
            .expect("routing object")
            .remove("officialAuth");
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        official.meta = Some(ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::DesktopCurrentLogin,
                account_id: None,
            }),
            ..Default::default()
        });
        let providers = HashMap::from([(official.id.clone(), official)]);

        let output = ProxyService::apply_codex_proxy_toml_config_with_provider_context(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
name = "Legacy Router"
requires_openai_auth = true
experimental_bearer_token = "PROXY_MANAGED"
"#,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            Some(&providers),
            None,
        )
        .expect("project Provider-owned official auth");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];

        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert!(route.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn codex_proxy_projection_preserves_only_active_remote_compaction_capability() {
        let cases = [
            (
                "Relay",
                Some("v2"),
                Some("unsupported"),
                "Relay",
                Some("v2"),
            ),
            (
                "OpenAI",
                Some("unsupported"),
                Some("v2"),
                "OpenAI",
                Some("unsupported"),
            ),
            ("Relay", None, Some("v2"), "Relay", None),
        ];

        for (
            active_name,
            active_capability,
            other_capability,
            expected_name,
            expected_capability,
        ) in cases
        {
            let active_capability = active_capability
                .map(|value| format!("remote_compaction = \"{value}\"\n"))
                .unwrap_or_default();
            let other_capability = other_capability
                .map(|value| format!("remote_compaction = \"{value}\"\n"))
                .unwrap_or_default();
            let provider = Provider::with_id(
                "relay".to_string(),
                "Relay".to_string(),
                json!({
                    "config": format!(
                        "model_provider = \"active\"\n\
                [model_providers.active]\nname = \"{active_name}\"\n\
                [model_providers.active.capabilities]\n{active_capability}external_web_access = true\n\
                [model_providers.other]\nname = \"Other\"\n\
                [model_providers.other.capabilities]\n{other_capability}"
                    )
                }),
                None,
            );
            let first = ProxyService::apply_codex_proxy_toml_config_for_provider(
                "",
                "http://127.0.0.1:5000/v1",
                Some(&provider),
            )
            .expect("project provider capability");
            let repeated = ProxyService::apply_codex_proxy_toml_config_for_provider(
                &first,
                "http://127.0.0.1:5000/v1",
                Some(&provider),
            )
            .expect("repeat provider projection");
            let parsed: toml::Value = toml::from_str(&first).expect("valid projected TOML");
            let repeated: toml::Value =
                toml::from_str(&repeated).expect("valid repeated projected TOML");
            let route_id = crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID;
            let route = &parsed["model_providers"][route_id];
            let repeated_route = &repeated["model_providers"][route_id];

            assert_eq!(route, repeated_route, "projection must be idempotent");
            assert_eq!(route["name"].as_str(), Some(expected_name));
            assert_eq!(route["base_url"].as_str(), Some("http://127.0.0.1:5000/v1"));
            assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
            assert_eq!(
                route["experimental_bearer_token"].as_str(),
                Some(PROXY_TOKEN_PLACEHOLDER)
            );
            assert_eq!(
                route
                    .get("capabilities")
                    .and_then(|capabilities| capabilities.get("remote_compaction"))
                    .and_then(toml::Value::as_str),
                expected_capability
            );
            assert!(
                route
                    .get("capabilities")
                    .and_then(toml::Value::as_table)
                    .is_none_or(|capabilities| capabilities.len()
                        == usize::from(expected_capability.is_some())),
                "only remote_compaction may be copied from provider capabilities"
            );
        }
    }

    #[test]
    fn codex_proxy_source_switch_clears_previous_compaction_capability() {
        let previous = Provider::with_id(
            "previous".to_string(),
            "Previous".to_string(),
            json!({
                "config": r#"model_provider = "previous"
[model_providers.previous]
name = "Previous"
[model_providers.previous.capabilities]
remote_compaction = "v2"
"#
            }),
            None,
        );
        let first = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "",
            "http://127.0.0.1:5000/v1",
            Some(&previous),
        )
        .expect("project previous provider");
        let next = Provider::with_id(
            "next".to_string(),
            "Next".to_string(),
            json!({
                "config": r#"model_provider = "next"
[model_providers.next]
name = "Next"
[model_providers.next.capabilities]
external_web_access = true
"#
            }),
            None,
        );
        let switched = ProxyService::apply_codex_proxy_toml_config_for_provider(
            &first,
            "http://127.0.0.1:5000/v1",
            Some(&next),
        )
        .expect("project next provider");
        let repeated = ProxyService::apply_codex_proxy_toml_config_for_provider(
            &switched,
            "http://127.0.0.1:5000/v1",
            Some(&next),
        )
        .expect("repeat next provider projection");
        let parsed: toml::Value = toml::from_str(&switched).expect("valid switched TOML");
        let repeated: toml::Value = toml::from_str(&repeated).expect("valid repeated TOML");
        let route_id = crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID;
        let route = &parsed["model_providers"][route_id];

        assert_eq!(
            route, &repeated["model_providers"][route_id],
            "switch projection must stay stable when reapplied"
        );
        assert_eq!(route["name"].as_str(), Some("Next"));
        assert_eq!(route["base_url"].as_str(), Some("http://127.0.0.1:5000/v1"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            route["experimental_bearer_token"].as_str(),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(route.get("capabilities").is_none());
    }

    #[test]
    fn codex_multirouter_takeover_uses_openai_name_only_when_remote_compaction_opted_in() {
        let mut provider = codex_multirouter_provider("provider_config");
        provider.settings_config["config"] = json!(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
name = "OpenAI"
"#
        );

        let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
            "",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
            None,
        )
        .expect("project remote compaction facade");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let route = &parsed["model_providers"]
            [crate::codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID];

        assert_eq!(route["name"].as_str(), Some("OpenAI"));
        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
    }

    #[tokio::test]
    #[serial]
    async fn codex_pool_policy_reprojects_current_router_and_preserves_auth_json() {
        use crate::proxy::providers::codex_oauth_auth::{
            CodexAccountPoolEntry, CodexAccountPoolPolicy, NATIVE_CODEX_ACCOUNT_ID,
        };

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("memory db"));
        let service = ProxyService::new(db.clone());
        let provider = codex_multirouter_provider("account_pool");
        db.save_provider("codex", &provider).expect("save router");
        db.set_current_provider("codex", &provider.id)
            .expect("select router");
        crate::settings::set_current_provider(&AppType::Codex, Some(&provider.id))
            .expect("select local router");

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        let original_auth = json!({
            "auth_mode": "chatgpt",
            "tokens": { "access_token": "desktop-token", "account_id": "desktop-account" }
        });
        crate::config::write_json_file(&crate::codex_config::get_codex_auth_path(), &original_auth)
            .expect("seed auth json");
        crate::codex_config::write_codex_live_config_atomic(Some(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
name = "OpenAI"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = false
experimental_bearer_token = "PROXY_MANAGED"
supports_websockets = false
"#,
        ))
        .expect("seed managed live config");

        let native_policy = CodexAccountPoolPolicy {
            enabled: true,
            entries: vec![CodexAccountPoolEntry {
                account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                enabled: true,
                reserve_percent: 5.0,
            }],
            desktop_account_id: None,
        };
        let native = service
            .reproject_current_codex_auth_facade_for_pool_policy(&native_policy)
            .expect("reproject native facade");
        assert!(native.facade_changed);
        assert!(native.codex_restart_required);
        assert_eq!(native.facade.as_deref(), Some("native_mixed"));
        let native_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read native live");
        assert!(native_live.contains("requires_openai_auth = true"));
        assert!(!native_live.contains("experimental_bearer_token"));
        assert_eq!(
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read auth after native"),
            original_auth
        );

        let managed_policy = CodexAccountPoolPolicy {
            enabled: true,
            entries: vec![CodexAccountPoolEntry {
                account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                enabled: false,
                reserve_percent: 5.0,
            }],
            desktop_account_id: None,
        };
        let managed = service
            .reproject_current_codex_auth_facade_for_pool_policy(&managed_policy)
            .expect("reproject managed facade");
        assert!(managed.facade_changed);
        assert!(managed.codex_restart_required);
        assert_eq!(managed.facade.as_deref(), Some("fully_managed"));
        let managed_live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read managed live");
        assert!(
            managed_live.contains("requires_openai_auth = true"),
            "fully managed routes still need the Desktop login facade"
        );
        assert!(managed_live.contains("experimental_bearer_token = \"PROXY_MANAGED\""));
        assert_eq!(
            crate::config::read_json_file::<Value>(&crate::codex_config::get_codex_auth_path())
                .expect("read auth after managed"),
            original_auth
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_pool_policy_reprojects_current_official_provider_and_preserves_auth_json() {
        use crate::proxy::providers::codex_oauth_auth::{
            CodexAccountPoolEntry, CodexAccountPoolPolicy, NATIVE_CODEX_ACCOUNT_ID,
        };

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("memory db"));
        let service = ProxyService::new(db.clone());
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::AccountPool,
                account_id: None,
            }),
            ..Default::default()
        });
        db.save_provider("codex", &provider)
            .expect("save official provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select official provider");
        crate::settings::set_current_provider(&AppType::Codex, Some(&provider.id))
            .expect("select local official provider");

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        let original_auth = br#"{"auth_mode":"chatgpt","tokens":{"access_token":"desktop-token","account_id":"desktop-account"}}"#;
        std::fs::write(crate::codex_config::get_codex_auth_path(), original_auth)
            .expect("seed auth json");
        crate::codex_config::write_codex_live_config_atomic(Some(
            r#"model_provider = "cc-switch-official"

[model_providers.cc-switch-official]
name = "OpenAI"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "PROXY_MANAGED"
supports_websockets = false
"#,
        ))
        .expect("seed managed live config");

        let native_policy = CodexAccountPoolPolicy {
            enabled: true,
            entries: vec![CodexAccountPoolEntry {
                account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                enabled: true,
                reserve_percent: 5.0,
            }],
            desktop_account_id: None,
        };
        let outcome = service
            .reproject_current_codex_auth_facade_for_pool_policy(&native_policy)
            .expect("reproject direct official facade");

        assert!(outcome.applied);
        assert!(outcome.facade_changed);
        assert_eq!(outcome.facade.as_deref(), Some("native_mixed"));
        let live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read projected live config");
        assert!(live.contains("openai_base_url = \"http://127.0.0.1:15721/v1\""));
        assert!(!live.contains("model_provider = \"custom\""));
        assert!(!live.contains("requires_openai_auth = true"));
        assert!(!live.contains("experimental_bearer_token"));
        assert_eq!(
            std::fs::read(crate::codex_config::get_codex_auth_path()).expect("read auth bytes"),
            original_auth
        );

        let managed_policy = CodexAccountPoolPolicy {
            enabled: true,
            entries: vec![CodexAccountPoolEntry {
                account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                enabled: false,
                reserve_percent: 5.0,
            }],
            desktop_account_id: None,
        };
        let outcome = service
            .reproject_current_codex_auth_facade_for_pool_policy(&managed_policy)
            .expect("reproject managed direct official facade");
        assert!(outcome.applied);
        assert!(outcome.facade_changed);
        assert_eq!(outcome.facade.as_deref(), Some("fully_managed"));
        let live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read managed projected live config");
        assert!(live.contains("model_provider = \"custom\""));
        assert!(live.contains("requires_openai_auth = true"));
        assert!(live.contains("experimental_bearer_token = \"PROXY_MANAGED\""));
        assert_eq!(
            std::fs::read(crate::codex_config::get_codex_auth_path()).expect("read auth bytes"),
            original_auth
        );
    }

    #[test]
    fn non_official_codex_takeover_keeps_only_catalog_only_openai_override() {
        let proxy_url = "http://127.0.0.1:5000/v1";
        let config = r#"model_provider = "previous"

[model_providers.previous]
base_url = "https://previous.example.invalid/v1"

[model_providers.openai]
model_catalog_url = "https://catalog.example.invalid/native"
"#;
        for has_legacy_endpoint in [false, true] {
            let input = if has_legacy_endpoint {
                format!("{config}base_url = \"https://legacy.example.invalid/v1\"\n")
            } else {
                config.to_string()
            };
            let output = ProxyService::apply_codex_proxy_toml_config_with_pool_policy(
                &input, proxy_url, None, None,
            )
            .expect("apply non-official proxy takeover");
            let parsed: toml::Value = toml::from_str(&output).expect("valid takeover config");
            let provider_id = crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID;
            let providers = &parsed["model_providers"];
            assert_eq!(parsed["model_provider"].as_str(), Some(provider_id));
            assert_eq!(parsed["openai_base_url"].as_str(), Some(proxy_url));
            assert_eq!(providers[provider_id]["base_url"].as_str(), Some(proxy_url));
            assert_eq!(
                providers[provider_id]["requires_openai_auth"].as_bool(),
                Some(true)
            );
            assert_eq!(
                providers[provider_id]["experimental_bearer_token"].as_str(),
                Some(PROXY_TOKEN_PLACEHOLDER)
            );
            assert!(providers.get("previous").is_none());
            if has_legacy_endpoint {
                assert!(providers.get("openai").is_none());
            } else {
                assert_eq!(
                    providers["openai"]["model_catalog_url"].as_str(),
                    Some("https://catalog.example.invalid/native")
                );
                assert!(providers["openai"].get("base_url").is_none());
            }
        }
    }

    #[test]
    fn apply_codex_proxy_toml_config_routes_builtin_official_with_native_auth() {
        let mut provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        let proxy_url = "http://127.0.0.1:5000/v1";

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "experimental_bearer_token = \"PROXY_MANAGED\"\n",
            proxy_url,
            Some(&provider),
        )
        .expect("apply official proxy config");
        let parsed: toml::Value = toml::from_str(&output).expect("valid official route");
        assert!(parsed.get("model_provider").is_none());
        assert_eq!(parsed["openai_base_url"].as_str(), Some(proxy_url));
        assert!(parsed.get("model_providers").is_none());
        assert!(parsed.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn apply_codex_proxy_toml_config_routes_managed_official_through_proxy_token() {
        let mut provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
                account_id: Some("managed-account".to_string()),
            }),
            ..Default::default()
        });

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("apply managed official proxy config");
        let parsed: toml::Value = toml::from_str(&output).expect("valid official route");
        let route =
            &parsed["model_providers"][crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID];

        assert_eq!(route["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            route["experimental_bearer_token"].as_str(),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        assert!(route.get("http_headers").is_none());
    }

    #[test]
    fn official_takeover_does_not_claim_an_unmarked_user_custom_provider() {
        let mut provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());
        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            r#"[model_providers.custom]
name = "User Local Gateway"
base_url = "http://127.0.0.1:9000/v1"
wire_api = "chat"
"#,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("apply official proxy without claiming user custom table");
        let parsed: toml::Value = toml::from_str(&output).expect("valid TOML");
        let custom = &parsed["model_providers"]["custom"];

        assert_eq!(custom["name"].as_str(), Some("User Local Gateway"));
        assert_eq!(
            custom["base_url"].as_str(),
            Some("http://127.0.0.1:9000/v1")
        );
        assert_eq!(custom["wire_api"].as_str(), Some("chat"));
    }

    #[test]
    fn apply_codex_proxy_toml_config_fails_closed_for_invalid_official_config() {
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        provider.category = Some("official".to_string());

        let result = ProxyService::apply_codex_proxy_toml_config_for_provider(
            "model_providers = 3\n",
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        );
        assert!(result.is_err());
    }

    #[test]
    fn apply_codex_proxy_toml_config_keeps_upstream_model_for_chat_provider() {
        let input = r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "config": input
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        let proxy_url = "http://127.0.0.1:5000/v1";
        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            proxy_url,
            Some(&provider),
        )
        .expect("apply chat proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some(proxy_url)
        );
        assert_eq!(
            parsed.get("openai_base_url").and_then(|v| v.as_str()),
            Some(proxy_url)
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_preserves_model_for_responses_provider() {
        let input = r#"
model_provider = "responses"
model = "upstream-responses-model"

[model_providers.responses]
name = "Responses"
base_url = "https://responses.example/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "responses".to_string(),
            "Responses".to_string(),
            json!({
                "config": input
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("apply responses proxy config");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("upstream-responses-model")
        );
    }

    #[test]
    fn apply_codex_proxy_toml_config_restores_upstream_model_for_responses_provider() {
        let input = r#"
model_provider = "responses"
model = "gpt-5.4"

[model_providers.responses]
name = "Responses"
base_url = "http://127.0.0.1:5000/v1"
wire_api = "responses"
"#;
        let mut provider = Provider::with_id(
            "responses".to_string(),
            "Responses".to_string(),
            json!({
                "config": r#"model_provider = "responses"
model = "upstream-responses-model"

[model_providers.responses]
name = "Responses"
base_url = "https://responses.example/v1"
wire_api = "responses"
"#
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        let output = ProxyService::apply_codex_proxy_toml_config_for_provider(
            input,
            "http://127.0.0.1:5000/v1",
            Some(&provider),
        )
        .expect("restore responses model");
        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        assert_eq!(
            parsed.get("model").and_then(|v| v.as_str()),
            Some("upstream-responses-model")
        );
    }

    #[test]
    fn update_toml_base_url_falls_back_to_top_level_base_url() {
        let input = r#"
model = "gpt-5.1-codex"
"#;

        let new_url = "http://127.0.0.1:5000/v1";
        let output = crate::codex_config::update_codex_toml_field(input, "base_url", new_url)
            .expect("update top-level base_url");

        let parsed: toml::Value =
            toml::from_str(&output).expect("updated config should be valid TOML");

        let base_url = parsed
            .get("base_url")
            .and_then(|v| v.as_str())
            .expect("base_url should exist");

        assert_eq!(base_url, new_url);
    }

    #[tokio::test]
    #[serial]
    async fn sync_claude_token_does_not_add_anthropic_api_key() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                    "ANTHROPIC_AUTH_TOKEN": "stale"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        let live_config = json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "fresh"
            }
        });

        service
            .sync_live_config_to_provider(&AppType::Claude, &live_config)
            .await
            .expect("sync");

        let updated = db
            .get_provider_by_id("p1", "claude")
            .expect("get provider")
            .expect("provider exists");
        let env = updated
            .settings_config
            .get("env")
            .and_then(|v| v.as_object())
            .expect("env object");

        assert_eq!(
            env.get("ANTHROPIC_AUTH_TOKEN").and_then(|v| v.as_str()),
            Some("fresh")
        );
        assert!(
            !env.contains_key("ANTHROPIC_API_KEY"),
            "should not add ANTHROPIC_API_KEY when absent"
        );
    }

    #[tokio::test]
    #[serial]
    async fn sync_claude_token_respects_existing_api_key_field() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.anthropic.com",
                    "ANTHROPIC_API_KEY": "stale"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        let live_config = json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "fresh"
            }
        });

        service
            .sync_live_config_to_provider(&AppType::Claude, &live_config)
            .await
            .expect("sync");

        let updated = db
            .get_provider_by_id("p1", "claude")
            .expect("get provider")
            .expect("provider exists");
        let env = updated
            .settings_config
            .get("env")
            .and_then(|v| v.as_object())
            .expect("env object");

        assert_eq!(
            env.get("ANTHROPIC_API_KEY").and_then(|v| v.as_str()),
            Some("fresh")
        );
        assert!(
            !env.contains_key("ANTHROPIC_AUTH_TOKEN"),
            "should not add ANTHROPIC_AUTH_TOKEN when absent"
        );
    }

    #[tokio::test]
    #[serial]
    async fn switch_proxy_target_updates_live_backup_when_taken_over() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "a-key"
                }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "b-key"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");

        // 模拟"已接管"状态：存在 Live 备份（内容不重要，会被热切换更新）
        db.save_live_backup("claude", "{\"env\":{}}")
            .await
            .expect("seed live backup");

        service
            .switch_proxy_target("claude", "b")
            .await
            .expect("switch proxy target");

        // 断言：本地 settings 的 current provider 已同步
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("b")
        );

        // 断言：Live 备份已更新为目标供应商配置（用于 stop_with_restore 恢复）
        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_provider_updates_claude_live_while_preserving_takeover_fields() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "a-key",
                    "ANTHROPIC_BASE_URL": "https://api.a.example",
                    "ANTHROPIC_MODEL": "claude-old"
                },
                "permissions": { "allow": ["Bash"] }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_API_KEY": "b-key",
                    "ANTHROPIC_BASE_URL": "https://api.b.example",
                    "ANTHROPIC_MODEL": "claude-new",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "deepseek-v4-flash",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": "DeepSeek V4 Flash",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "deepseek-v4-pro[1M]",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "DeepSeek V4 Pro",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "deepseek-v4-ultra [1m]",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "deepseek-v4-pro[1M]"
                },
                "permissions": { "allow": ["Read"] }
            }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "claude",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                    "ANTHROPIC_API_KEY": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_MODEL": "stale-model",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Stale Sonnet",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "stale-subagent"
                },
                "permissions": { "allow": ["Bash"] }
            }))
            .expect("seed taken-over live file");

        service
            .hot_switch_provider("claude", "b")
            .await
            .expect("hot switch provider");

        let live = service.read_claude_live().expect("read live config");
        assert_eq!(
            live.get("permissions"),
            provider_b.settings_config.get("permissions"),
            "provider-derived live settings should be refreshed"
        );
        assert_eq!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_API_KEY"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER),
            "takeover token placeholder should be preserved"
        );
        assert_eq!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721"),
            "takeover proxy URL should remain active"
        );
        assert!(
            live.get("env")
                .and_then(|env| env.get("ANTHROPIC_MODEL"))
                .is_none(),
            "fallback model override should be removed in takeover mode"
        );
        let live_env = live
            .get("env")
            .and_then(|env| env.as_object())
            .expect("live env");
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-haiku-4-5"),
            "takeover mode should expose a stable Haiku role model"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("DeepSeek V4 Flash"),
            "model menu should show the current provider Haiku display name"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-sonnet-5[1M]"),
            "Sonnet role should carry the local 1M declaration for Claude Code"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("DeepSeek V4 Pro"),
            "stale model display names should be replaced during hot switch"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .and_then(|v| v.as_str()),
            Some("claude-opus-5[1M]"),
            "Opus role should preserve the current provider 1M capability marker"
        );
        assert_eq!(
            live_env
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL_NAME")
                .and_then(|v| v.as_str()),
            Some("deepseek-v4-ultra"),
            "implicit display names should strip the local 1M marker"
        );
        assert_eq!(
            live_env
                .get("CLAUDE_CODE_SUBAGENT_MODEL")
                .and_then(|v| v.as_str()),
            Some("deepseek-v4-pro[1M]"),
            "subagent model should follow the target provider during hot switch"
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_provider_serializes_same_app_switches() {
        use tokio::time::{sleep, Duration};

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "a-key" } }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "b-key" } }),
            None,
        );
        let provider_c = Provider::with_id(
            "c".to_string(),
            "C".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "c-key" } }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.save_provider("claude", &provider_c)
            .expect("save provider c");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup("claude", "{\"env\":{}}")
            .await
            .expect("seed live backup");

        let guard = service.lock_switch_for_test("claude").await;
        let service_for_b = service.clone();
        let service_for_c = service.clone();

        let switch_b = tokio::spawn(async move {
            service_for_b
                .hot_switch_provider("claude", "b")
                .await
                .expect("switch to b")
        });
        sleep(Duration::from_millis(20)).await;
        let switch_c = tokio::spawn(async move {
            service_for_c
                .hot_switch_provider("claude", "c")
                .await
                .expect("switch to c")
        });

        sleep(Duration::from_millis(20)).await;
        drop(guard);

        let outcome_b = switch_b.await.expect("join switch b");
        let outcome_c = switch_c.await.expect("join switch c");
        assert!(outcome_b.logical_target_changed);
        assert!(outcome_c.logical_target_changed);

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::Claude)
                .expect("effective current"),
            Some("c".to_string())
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("c")
        );
        assert_eq!(
            db.get_current_provider("claude").expect("db current"),
            Some("c".to_string())
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_c.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
    }

    #[tokio::test]
    #[serial]
    async fn automatic_failover_rechecks_takeover_flag_and_queue_after_waiting() {
        use crate::proxy::failover_switch::FailoverSwitchManager;

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let manager = FailoverSwitchManager::new(db.clone());
        for id in ["a", "b"] {
            let provider = Provider::with_id(
                id.to_string(),
                id.to_string(),
                json!({ "env": { "ANTHROPIC_MODEL": id } }),
                None,
            );
            db.save_provider("claude", &provider)
                .expect("save provider");
        }
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        db.add_to_failover_queue("claude", "a")
            .expect("enqueue primary");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        let original_backup = r#"{ "env": { "ANTHROPIC_MODEL": "a" } }"#;
        db.save_live_backup("claude", original_backup)
            .await
            .expect("seed live backup");
        let live_path = crate::config::get_claude_settings_path();
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721",
                    "ANTHROPIC_API_KEY": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_MODEL": "a"
                }
            }))
            .expect("seed taken-over live file");
        let original_live = std::fs::read(&live_path).expect("read original live bytes");

        for (takeover, failover, queued) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let guard = service.lock_switch_for_test("claude").await;
            db.set_proxy_takeover_enabled("claude", true)
                .expect("enable takeover");
            db.set_auto_failover_enabled("claude", true)
                .expect("enable failover");
            db.add_to_failover_queue("claude", "b")
                .expect("enqueue standby");
            let switch = manager.try_switch_active_takeover(
                &service,
                "claude",
                "b",
                AutomaticSwitchReason::Failover,
            );
            tokio::pin!(switch);
            assert!(futures::poll!(switch.as_mut()).is_pending());

            db.set_proxy_takeover_enabled("claude", takeover)
                .expect("update takeover");
            db.set_auto_failover_enabled("claude", failover)
                .expect("update failover");
            if !queued {
                db.remove_from_failover_queue("claude", "b")
                    .expect("dequeue standby");
            }
            drop(guard);

            assert!(!switch.await.expect("recheck failover eligibility"));
            assert_eq!(
                db.get_current_provider("claude")
                    .expect("db current")
                    .as_deref(),
                Some("a")
            );
            assert_eq!(
                crate::settings::get_current_provider(&AppType::Claude).as_deref(),
                Some("a")
            );
            assert_eq!(
                db.get_live_backup("claude")
                    .await
                    .expect("get live backup")
                    .expect("backup exists")
                    .original_config,
                original_backup
            );
            assert_eq!(
                std::fs::read(&live_path).expect("read retained live bytes"),
                original_live
            );
        }

        db.add_to_failover_queue("claude", "b")
            .expect("reenqueue standby");
        assert!(manager
            .try_switch_active_takeover(&service, "claude", "b", AutomaticSwitchReason::Failover)
            .await
            .expect("switch to eligible standby"));
        assert_eq!(
            db.get_current_provider("claude")
                .expect("db current")
                .as_deref(),
            Some("b")
        );

        let marked_backup = r#"{ "env": { "ANTHROPIC_MODEL": "backed-up-model" } }"#;
        db.save_live_backup("claude", marked_backup)
            .await
            .expect("mark live backup");
        let mut marked_live = std::fs::read(&live_path).expect("read switched live bytes");
        marked_live.push(b' ');
        std::fs::write(&live_path, &marked_live).expect("mark live bytes");
        assert!(!manager
            .try_switch_active_takeover(&service, "claude", "b", AutomaticSwitchReason::Failover)
            .await
            .expect("skip already current standby"));
        assert_eq!(
            db.get_live_backup("claude")
                .await
                .expect("get live backup")
                .expect("backup exists")
                .original_config,
            marked_backup
        );
        assert_eq!(
            std::fs::read(&live_path).expect("read retained live bytes"),
            marked_live
        );
    }

    #[tokio::test]
    #[serial]
    async fn circuit_breaker_recovery_rechecks_current_provider_and_priority_after_waiting() {
        use crate::proxy::failover_switch::FailoverSwitchManager;

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let manager = FailoverSwitchManager::new(db.clone());
        for (id, priority) in [("a", 1), ("b", 2), ("c", 3)] {
            let mut provider = Provider::with_id(
                id.to_string(),
                id.to_string(),
                json!({ "env": { "ANTHROPIC_MODEL": id } }),
                None,
            );
            provider.sort_index = Some(priority);
            provider.in_failover_queue = true;
            db.save_provider("claude", &provider)
                .expect("save provider");
        }
        db.set_current_provider("claude", "c")
            .expect("set db current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("c"))
            .expect("set local current provider");
        db.set_proxy_takeover_enabled("claude", true)
            .expect("enable takeover");
        db.set_auto_failover_enabled("claude", true)
            .expect("enable failover");

        let guard = service.lock_switch_for_test("claude").await;
        let recovery = manager.try_switch_active_takeover(
            &service,
            "claude",
            "b",
            AutomaticSwitchReason::Recovery,
        );
        tokio::pin!(recovery);
        assert!(futures::poll!(recovery.as_mut()).is_pending());
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("select higher-priority local provider");
        drop(guard);
        assert!(!recovery.await.expect("recheck effective current provider"));
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some("a")
        );
        assert_eq!(
            db.get_current_provider("claude")
                .expect("db current")
                .as_deref(),
            Some("c")
        );

        crate::settings::set_current_provider(&AppType::Claude, Some("c"))
            .expect("select lower-priority local provider");
        let guard = service.lock_switch_for_test("claude").await;
        let recovery = manager.try_switch_active_takeover(
            &service,
            "claude",
            "b",
            AutomaticSwitchReason::Recovery,
        );
        tokio::pin!(recovery);
        assert!(futures::poll!(recovery.as_mut()).is_pending());
        let mut standby = db
            .get_provider_by_id("b", "claude")
            .expect("read standby")
            .expect("standby exists");
        standby.sort_index = Some(3);
        db.save_provider("claude", &standby)
            .expect("reorder standby to the current priority");
        drop(guard);
        assert!(!recovery.await.expect("recheck queue priority"));

        standby.sort_index = Some(2);
        db.save_provider("claude", &standby)
            .expect("restore higher standby priority");
        assert!(manager
            .try_switch_active_takeover(&service, "claude", "b", AutomaticSwitchReason::Recovery)
            .await
            .expect("switch to higher-priority standby"));
        assert_eq!(
            db.get_current_provider("claude")
                .expect("db current")
                .as_deref(),
            Some("b")
        );
    }

    #[tokio::test]
    #[serial]
    async fn restore_waits_for_hot_switch_and_restores_latest_backup() {
        use tokio::time::{sleep, Duration};

        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "A".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "a-key" } }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "B".to_string(),
            json!({ "env": { "ANTHROPIC_API_KEY": "b-key" } }),
            None,
        );

        db.save_provider("claude", &provider_a)
            .expect("save provider a");
        db.save_provider("claude", &provider_b)
            .expect("save provider b");
        db.set_current_provider("claude", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Claude, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "claude",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_claude_live(&json!({ "env": { "ANTHROPIC_API_KEY": "stale" } }))
            .expect("seed live file");

        let guard = service.lock_switch_for_test("claude").await;
        let service_for_switch = service.clone();
        let service_for_restore = service.clone();

        let switch_to_b = tokio::spawn(async move {
            service_for_switch
                .hot_switch_provider("claude", "b")
                .await
                .expect("switch to b")
        });
        sleep(Duration::from_millis(20)).await;
        let restore = tokio::spawn(async move {
            service_for_restore
                .restore_live_config_for_app_with_policy(
                    &AppType::Claude,
                    LiveRestorePolicy::RestoreBackup,
                )
                .await
                .expect("restore claude live")
        });

        sleep(Duration::from_millis(20)).await;
        drop(guard);

        let outcome = switch_to_b.await.expect("join switch");
        restore.await.expect("join restore");
        assert!(outcome.logical_target_changed);

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::Claude)
                .expect("effective current"),
            Some("b".to_string())
        );

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let expected = serde_json::to_string(&provider_b.settings_config).expect("serialize");
        assert_eq!(backup.original_config, expected);
        assert_eq!(
            service.read_claude_live().expect("read live"),
            provider_b.settings_config
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_applies_claude_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        db.set_config_snippet(
            "claude",
            Some(
                serde_json::json!({
                    "includeCoAuthoredBy": false
                })
                .to_string(),
            ),
        )
        .expect("set common config snippet");

        let service = ProxyService::new(db.clone());

        let mut provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "token",
                    "ANTHROPIC_BASE_URL": "https://claude.example"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        service
            .update_live_backup_from_provider("claude", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("claude")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");

        assert_eq!(
            stored.get("includeCoAuthoredBy").and_then(|v| v.as_bool()),
            Some(false),
            "common config should be applied into Claude restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_applies_codex_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        db.set_config_snippet(
            "codex",
            Some("disable_response_storage = true\n".to_string()),
        )
        .expect("set common config snippet");

        let service = ProxyService::new(db.clone());

        let mut provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "token"
                },
                "config": r#"model_provider = "any"
model = "gpt-5"

[model_providers.any]
base_url = "https://codex.example/v1"
"#
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");

        assert!(
            config.contains("disable_response_storage = true"),
            "common config should be applied into Codex restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn explicit_codex_common_edit_survives_takeover_backup_and_live_publication() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let (_, proxy_url) = service.build_proxy_urls().await.expect("fixture proxy URL");
        let old_config = "approval_policy = \"on-request\"\nfeatures = { memories = true }\n";
        let original_config = r#"approval_policy = "on-request"
features = { memories = true, shell_tool = false }

[mcp_servers.retain]
command = "retain-command"
"#;
        let new_config = "approval_policy = \"never\"\n";
        let edit = CodexCommonConfigEdit::new(Some(old_config), Some(new_config))
            .expect("parse explicit edit");
        db.set_config_snippet("codex", Some(new_config.to_string()))
            .expect("persist edited Common Config");
        // Only a fixture account identifier; no credential is needed to
        // verify that takeover does not rewrite the OAuth auth document.
        let native_auth = json!({"auth_mode": "chatgpt", "tokens": {"account_id": "fixture"}});
        let assert_preferences = |config: &toml::Value| {
            assert_eq!(config["approval_policy"].as_str(), Some("never"));
            assert!(config["features"].get("memories").is_none());
            assert_eq!(config["features"]["shell_tool"].as_bool(), Some(false));
            assert_eq!(
                config["mcp_servers"]["retain"]["command"].as_str(),
                Some("retain-command"),
                "explicit preference edits must not bypass takeover MCP handling"
            );
        };

        for official in [false, true] {
            let provider_config = if official {
                ""
            } else {
                r#"model_provider = "fixture"
model = "fixture-model"

[model_providers.fixture]
name = "Fixture"
base_url = "https://provider.example.invalid/v1"
wire_api = "responses"
"#
            };
            let mut provider = Provider::with_id(
                if official {
                    crate::database::CODEX_OFFICIAL_PROVIDER_ID
                } else {
                    "fixture"
                }
                .to_string(),
                "Fixture".to_string(),
                json!({"auth": {}, "config": provider_config}),
                None,
            );
            provider.category = Some(if official { "official" } else { "custom" }.to_string());
            provider.meta = Some(crate::provider::ProviderMeta {
                common_config_enabled: Some(true),
                ..Default::default()
            });
            crate::codex_config::write_codex_live_atomic(&native_auth, Some(original_config))
                .expect("seed native live config");
            db.save_live_backup(
                "codex",
                &json!({"auth": native_auth, "config": original_config}).to_string(),
            )
            .await
            .expect("seed recovery backup");

            service
                .update_live_backup_from_provider_with_edit_after_switch_lock(
                    "codex",
                    &provider,
                    Some(&edit),
                )
                .await
                .expect("update backup candidate");
            let backup = db.get_live_backup("codex").await.unwrap().unwrap();
            let backup: Value = serde_json::from_str(&backup.original_config).unwrap();
            let config: toml::Value = backup["config"].as_str().unwrap().parse().unwrap();
            assert_preferences(&config);
            assert_eq!(backup["auth"], native_auth);
            assert!(config.get("openai_base_url").is_none());
            if !official {
                assert_eq!(config["model_provider"].as_str(), Some("fixture"));
                assert_eq!(
                    config["model_providers"]["fixture"]["base_url"].as_str(),
                    Some("https://provider.example.invalid/v1")
                );
            }

            service
                .sync_codex_live_from_provider_while_proxy_active_with_edit(&provider, Some(&edit))
                .await
                .expect("publish edited takeover candidate");
            let live = service.read_codex_live().expect("read fixture live config");
            let config: toml::Value = live["config"].as_str().unwrap().parse().unwrap();
            assert_preferences(&config);
            assert_eq!(live["auth"], native_auth);
            assert_eq!(config["openai_base_url"].as_str(), Some(proxy_url.as_str()));
            if official {
                assert!(config.get("model_provider").is_none());
            } else {
                let id = crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID;
                assert_eq!(config["model_provider"].as_str(), Some(id));
                assert_eq!(
                    config["model_providers"][id]["experimental_bearer_token"].as_str(),
                    Some(PROXY_TOKEN_PLACEHOLDER)
                );
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn explicit_codex_common_edit_rebuilds_takeover_from_latest_native_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let (_, proxy_url) = service.build_proxy_urls().await.unwrap();
        let edit = CodexCommonConfigEdit::new(
            Some("approval_policy = \"on-request\"\n"),
            Some("approval_policy = \"never\"\n"),
        )
        .unwrap();
        db.set_config_snippet("codex", Some("approval_policy = \"never\"\n".to_owned()))
            .unwrap();
        let native_auth = json!({"auth_mode": "chatgpt", "tokens": {"account_id": "fixture"}});
        let original = r#"approval_policy = "on-request"
sandbox_mode = "read-only"
model_verbosity = "medium"

[mcp_servers.fixture]
command = "original-command"
"#;
        let latest = r#"approval_policy = "on-request"
sandbox_mode = "workspace-write"
model = "unrelated-native-model"

[mcp_servers.fixture]
command = "edited-command"
"#;
        let mut provider = Provider::with_id(
            "fixture".to_owned(),
            "Fixture".to_owned(),
            json!({"auth": {}, "config": r#"model_provider = "fixture"
model = "fixture-model"

[model_providers.fixture]
name = "Fixture"
base_url = "https://provider.example.invalid/v1"
wire_api = "responses"
"#}),
            None,
        );
        provider.meta = Some(crate::provider::ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });
        crate::codex_config::write_codex_live_atomic(&native_auth, Some(original)).unwrap();
        // Inject an external write after the first takeover plan has been built.
        // Reconciliation must rebuild from these bytes instead of reusing that plan.
        crate::codex_config::set_test_codex_reconcile_mutations(vec![latest.as_bytes().to_vec()]);
        service
            .sync_codex_live_from_provider_while_proxy_active_with_edit(&provider, Some(&edit))
            .await
            .unwrap();

        let live = service.read_codex_live().unwrap();
        let config: toml::Value = live["config"].as_str().unwrap().parse().unwrap();
        assert_eq!(config["approval_policy"].as_str(), Some("never"));
        assert_eq!(config["sandbox_mode"].as_str(), Some("workspace-write"));
        assert!(config.get("model_verbosity").is_none());
        assert_eq!(
            config["mcp_servers"]["fixture"]["command"].as_str(),
            Some("edited-command")
        );
        assert_eq!(config["model"].as_str(), Some("fixture-model"));
        let id = crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID;
        assert_eq!(config["model_provider"].as_str(), Some(id));
        assert_eq!(
            config["model_providers"][id]["base_url"].as_str(),
            Some(proxy_url.as_str())
        );
        assert_eq!(live["auth"], native_auth);
        assert!(db.get_live_backup("codex").await.unwrap().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn explicit_codex_common_edit_survives_restoring_stopped_takeover() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let (_, proxy_url) = service.build_proxy_urls().await.unwrap();
        let original_preferences =
            "approval_policy = \"on-request\"\nfeatures = { memories = true }\n";
        let new_preferences = "approval_policy = \"never\"\n";
        let edit =
            CodexCommonConfigEdit::new(Some(original_preferences), Some(new_preferences)).unwrap();
        let shared_mcp = "[mcp_servers.retain]\ncommand = \"retain-command\"\n";
        let native_config = format!(
            "{original_preferences}\n[model_providers.openai]\nmodel_catalog_url = \"https://catalog.example.invalid/openai.json\"\n\n{shared_mcp}"
        );
        let takeover_config = format!(
            "{original_preferences}openai_base_url = \"{proxy_url}\"\nmodel_catalog_json = \"fixture-catalog.json\"\n\n[model_providers.openai]\nmodel_catalog_url = \"https://catalog.example.invalid/openai.json\"\n\n{shared_mcp}"
        );
        let auth = json!({"auth_mode": "chatgpt", "tokens": {"account_id": "fixture"}});
        let auth_path = crate::codex_config::get_codex_auth_path();
        crate::codex_config::write_codex_live_atomic(&auth, Some(&takeover_config)).unwrap();
        let auth_bytes = std::fs::read(&auth_path).unwrap();
        db.save_live_backup(
            "codex",
            &json!({"auth": auth, "config": native_config}).to_string(),
        )
        .await
        .unwrap();
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "Fixture".to_string(),
            json!({"auth": {}}),
            None,
        );
        provider.category = Some("official".to_string());
        assert!(!service.is_running().await);
        assert!(service.detect_takeover_in_live_config_for_app(&AppType::Codex));
        let _switch_guard = service.switch_locks.lock_for_app("codex").await;
        service
            .update_live_backup_from_provider_with_edit_after_switch_lock(
                "codex",
                &provider,
                Some(&edit),
            )
            .await
            .unwrap();
        service
            .apply_codex_common_edit_to_live_while_proxy_inactive(&edit)
            .unwrap();
        assert!(service.detect_takeover_in_live_config_for_app(&AppType::Codex));
        assert_eq!(std::fs::read(&auth_path).unwrap(), auth_bytes);
        let config: toml::Value = crate::codex_config::read_codex_config_text()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(config["approval_policy"].as_str(), Some("never"));
        assert!(!config
            .get("features")
            .is_some_and(|table| table.get("memories").is_some()));
        assert_eq!(config["openai_base_url"].as_str(), Some(proxy_url.as_str()));
        assert_eq!(
            config["model_catalog_json"].as_str(),
            Some("fixture-catalog.json")
        );
        assert_eq!(
            config["model_providers"]["openai"]["model_catalog_url"].as_str(),
            Some("https://catalog.example.invalid/openai.json")
        );
        assert_eq!(
            config["mcp_servers"]["retain"]["command"].as_str(),
            Some("retain-command")
        );

        service
            .restore_live_config_for_app_with_fallback_inner(&AppType::Codex)
            .await
            .unwrap();
        assert!(!service.detect_takeover_in_live_config_for_app(&AppType::Codex));
        assert_eq!(std::fs::read(&auth_path).unwrap(), auth_bytes);
        let restored: toml::Value = crate::codex_config::read_codex_config_text()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(restored["approval_policy"].as_str(), Some("never"));
        assert_eq!(
            restored["model_providers"]["openai"]["model_catalog_url"].as_str(),
            Some("https://catalog.example.invalid/openai.json")
        );
        assert!(!restored
            .get("features")
            .is_some_and(|table| table.get("memories").is_some()));
        assert_eq!(
            restored["mcp_servers"]["retain"]["command"].as_str(),
            Some("retain-command")
        );
    }

    #[tokio::test]
    #[serial]
    async fn explicit_codex_common_edit_does_not_treat_invalid_live_as_a_missing_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "Fixture".to_string(),
            json!({"auth": {}, "config": ""}),
            None,
        );
        let edit = CodexCommonConfigEdit::new(None, Some("approval_policy = \"never\"\n")).unwrap();
        crate::codex_config::write_codex_live_atomic(&json!({}), Some("# native preferences\n"))
            .unwrap();
        let auth_path = crate::codex_config::get_codex_auth_path();
        let invalid_auth = "{ invalid";
        std::fs::write(&auth_path, invalid_auth).unwrap();
        let _switch_guard = service.switch_locks.lock_for_app("codex").await;
        assert!(service
            .update_live_backup_from_provider_with_edit_after_switch_lock(
                "codex",
                &provider,
                Some(&edit),
            )
            .await
            .is_err());
        assert!(db.get_live_backup("codex").await.unwrap().is_none());
        assert!(service
            .sync_codex_live_from_provider_while_proxy_active_with_edit(&provider, Some(&edit))
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), invalid_auth);
        assert_eq!(
            crate::codex_config::read_codex_config_text().unwrap(),
            "# native preferences\n"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_multirouter_combines_common_and_user_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        db.set_config_snippet(
            "codex",
            Some(
                "model_reasoning_effort = \"medium\"\n[mcp_servers.matrix]\ncommand = \"node\"\n"
                    .to_string(),
            ),
        )
        .expect("set common config");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": { "OPENAI_API_KEY": "original-token" },
                "config": "approval_policy = \"on-request\"\n[desktop]\nshow_context_window_usage = true\n"
            }))
            .expect("serialize seed backup"),
        )
        .await
        .expect("seed backup");

        let service = ProxyService::new(db.clone());
        let provider = Provider::with_id(
            "codex-multirouter".to_string(),
            "Router".to_string(),
            json!({
                "auth": {},
                "modelCatalog": { "models": [{ "model": "qwen" }] },
                "codexRouting": {
                    "enabled": true,
                    "routes": [{ "id": "qwen", "enabled": true }]
                }
            }),
            None,
        );

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update multirouter backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(Value::as_str)
            .expect("config string");
        let parsed: toml::Value = toml::from_str(config).expect("parse backup TOML");

        assert_eq!(
            parsed.get("approval_policy").and_then(toml::Value::as_str),
            Some("on-request"),
            "user-owned backup fields must survive"
        );
        assert_eq!(
            parsed
                .get("desktop")
                .and_then(|value| value.get("show_context_window_usage"))
                .and_then(toml::Value::as_bool),
            Some(true),
            "unknown desktop fields must survive"
        );
        assert_eq!(
            parsed
                .get("model_reasoning_effort")
                .and_then(toml::Value::as_str),
            Some("medium"),
            "authoritative Common Config must be materialized"
        );
        assert_eq!(
            parsed
                .get("mcp_servers")
                .and_then(|value| value.get("matrix"))
                .and_then(|value| value.get("command"))
                .and_then(toml::Value::as_str),
            Some("node"),
            "Common Config MCP entries must not be lost"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_preserves_codex_mcp_servers() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": {
                    "OPENAI_API_KEY": "old-token"
                },
                "config": r#"model_provider = "any"
model = "gpt-4"

[model_providers.any]
base_url = "https://old.example/v1"

[mcp_servers.echo]
command = "npx"
args = ["echo-server"]
"#
            }))
            .expect("serialize seed backup"),
        )
        .await
        .expect("seed live backup");

        let provider = Provider::with_id(
            "p2".to_string(),
            "P2".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "new-token"
                },
                "config": r#"model_provider = "any"
model = "gpt-5"

[model_providers.any]
base_url = "https://new.example/v1"
"#
            }),
            None,
        );

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");

        assert!(
            config.contains("[mcp_servers.echo]"),
            "existing Codex MCP section should survive proxy hot-switch backup update"
        );
        assert!(
            config.contains("https://new.example/v1"),
            "provider-specific base_url should still update to the new provider"
        );
    }

    #[test]
    fn merge_codex_user_config_preserves_context_window_until_provider_overrides() {
        let existing = r#"model_provider = "old"
model = "old-model"
model_context_window = 262144
approval_policy = "on-request"

[model_providers.old]
base_url = "https://old.example/v1"
"#;
        let target_without_context = r#"model_provider = "new"
model = "new-model"

[model_providers.new]
base_url = "https://new.example/v1"
"#;
        let merged = ProxyService::merge_codex_user_config_with_provider_config(
            existing,
            target_without_context,
        )
        .expect("merge without context");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed
                .get("model_context_window")
                .and_then(|value| value.as_integer()),
            Some(262_144),
            "target providers that omit context_window should not erase the user's Codex context display"
        );
        assert_eq!(
            parsed
                .get("model_provider")
                .and_then(|value| value.as_str()),
            Some("new")
        );

        let target_with_context = r#"model_provider = "new"
model = "new-model"
model_context_window = 1000000
"#;
        let overridden = ProxyService::merge_codex_user_config_with_provider_config(
            existing,
            target_with_context,
        )
        .expect("merge with context");
        let parsed_override: toml::Value =
            toml::from_str(&overridden).expect("parse overridden config");
        assert_eq!(
            parsed_override
                .get("model_context_window")
                .and_then(|value| value.as_integer()),
            Some(1_000_000),
            "provider-specific explicit context_window should still win"
        );
    }

    #[test]
    fn merge_codex_proxy_switch_keeps_native_preferences_and_replaces_routing() {
        let existing = r#"model_provider = "old"
model = "old-model"
approval_policy = "on-request"
features = { plugins = true, memories = true }

[model_providers.old]
base_url = "https://old.example.invalid/v1"

[model_providers.openai]
model_catalog_url = "https://catalog.example.invalid/native"

[mcp_servers.shared]
command = "old-command"
"#;
        let target = r#"model_provider = "new"
model = "new-model"
approval_policy = "never"
features = { plugins = false, code_mode = true }

[model_providers.new]
base_url = "https://new.example.invalid/v1"

[model_providers.secondary]
base_url = "https://secondary.example.invalid/v1"

[mcp_servers.shared]
command = "new-command"
"#;

        let merged = ProxyService::merge_codex_user_config_with_provider_config(existing, target)
            .expect("merge proxy switch");
        let config: toml::Value = toml::from_str(&merged).expect("parse merged config");
        assert_eq!(config["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(config["features"]["plugins"].as_bool(), Some(true));
        assert_eq!(config["features"]["memories"].as_bool(), Some(true));
        assert_eq!(config["features"]["code_mode"].as_bool(), Some(true));
        assert_eq!(config["model_provider"].as_str(), Some("new"));
        assert_eq!(config["model"].as_str(), Some("new-model"));
        let providers = &config["model_providers"];
        assert!(providers.get("old").is_none());
        assert_eq!(
            providers["new"]["base_url"].as_str(),
            Some("https://new.example.invalid/v1")
        );
        assert_eq!(
            providers["secondary"]["base_url"].as_str(),
            Some("https://secondary.example.invalid/v1")
        );
        assert_eq!(
            providers["openai"]["model_catalog_url"].as_str(),
            Some("https://catalog.example.invalid/native")
        );
        assert_eq!(
            config["mcp_servers"]["shared"]["command"].as_str(),
            Some("new-command")
        );
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_codex_provider_preserves_provider_model_provider_in_backup_and_restore() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "RightCode".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "rightcode-key"
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5.4"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "AiHubMix".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "aihubmix-key"
                },
                "config": r#"model_provider = "aihubmix"
model = "gpt-5.4"

[model_providers.aihubmix]
name = "AiHubMix"
base_url = "https://aihubmix.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize provider a"),
        )
        .await
        .expect("seed live backup");
        service
            .write_codex_live(&json!({
                "auth": {
                    "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                },
                "config": r#"model_provider = "rightcode"
model = "gpt-5.4"

[model_providers.rightcode]
name = "RightCode"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }))
            .expect("seed taken-over Codex live config");

        service
            .hot_switch_provider("codex", "b")
            .await
            .expect("hot switch Codex provider");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let backup_config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("backup config string");
        let parsed_backup: toml::Value =
            toml::from_str(backup_config).expect("parse backup config");
        assert_eq!(
            parsed_backup.get("model_provider").and_then(|v| v.as_str()),
            Some("aihubmix"),
            "provider-derived restore backup should preserve the provider's model_provider"
        );
        let backup_model_providers = parsed_backup
            .get("model_providers")
            .and_then(|v| v.as_table())
            .expect("backup model_providers");
        assert!(backup_model_providers.get("custom").is_none());
        assert_eq!(
            backup_model_providers
                .get("aihubmix")
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("https://aihubmix.example/v1"),
            "provider id should point at the hot-switched provider endpoint"
        );

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");
        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID),
            "hot-switched takeover live config should expose the local custom proxy provider"
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1"),
            "local custom provider should point at the local proxy during takeover"
        );
        assert_eq!(
            parsed_live.get("openai_base_url").and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1"),
            "historical built-in OpenAI sessions must use the same local takeover route"
        );

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore Codex live config");

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");
        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some("aihubmix"),
            "restored Codex live config should preserve the provider's model_provider"
        );
        assert!(
            parsed_live.get("openai_base_url").is_none(),
            "restoring the provider snapshot must remove CCSM's startup fallback route"
        );
        assert_eq!(
            live.get("auth")
                .and_then(|auth| auth.get("OPENAI_API_KEY"))
                .and_then(|v| v.as_str()),
            Some("aihubmix-key"),
            "restore should still use the hot-switched provider auth"
        );
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_codex_chat_provider_updates_live_provider_display() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let provider_a = Provider::with_id(
            "a".to_string(),
            "Responses".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "responses-key"
                },
                "config": r#"model_provider = "stable"
model = "responses-model"

[model_providers.stable]
name = "Stable"
base_url = "https://responses.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        let mut provider_b = Provider::with_id(
            "b".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "deepseek-key"
                },
                "config": r#"model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }),
            None,
        );
        provider_b.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider");
        let provider_a_backup = json!({
            "auth": {
                "OPENAI_API_KEY": "responses-key"
            },
            "config": r#"approval_policy = "on-request"
sandbox_mode = "workspace-write"
model_provider = "stable"
model = "responses-model"

[workspace_write]
network_access = true

[projects."C:/work"]
trust_level = "trusted"

[model_providers.stable]
name = "Stable"
base_url = "https://responses.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#
        });
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a_backup).expect("serialize provider a backup"),
        )
        .await
        .expect("seed live backup");
        service
            .write_codex_live(&json!({
                "auth": {
                    "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER
                },
                "config": r#"approval_policy = "on-request"
sandbox_mode = "workspace-write"
model_provider = "stable"
model = "responses-model"

[workspace_write]
network_access = true

[projects."C:/work"]
trust_level = "trusted"

[model_providers.stable]
name = "Stable"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#
            }))
            .expect("seed taken-over Codex live config");

        service
            .hot_switch_provider("codex", "b")
            .await
            .expect("hot switch Codex provider");

        let live = service.read_codex_live().expect("read Codex live config");
        let live_config = live
            .get("config")
            .and_then(|v| v.as_str())
            .expect("live config string");
        let parsed_live: toml::Value = toml::from_str(live_config).expect("parse live config");

        assert_eq!(
            parsed_live.get("model_provider").and_then(|v| v.as_str()),
            Some(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID),
            "taken-over Codex live config should expose the local custom proxy provider"
        );
        assert_eq!(
            parsed_live
                .get("model_providers")
                .and_then(|v| v.get(crate::codex_config::CC_SWITCH_CODEX_MODEL_PROVIDER_ID))
                .and_then(|v| v.get("base_url"))
                .and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1"),
            "local custom provider should be routed through the local proxy"
        );
        assert_eq!(
            parsed_live.get("openai_base_url").and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1"),
            "historical built-in OpenAI sessions must use the same local takeover route"
        );
        assert_eq!(
            parsed_live.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            parsed_live.get("approval_policy").and_then(|v| v.as_str()),
            Some("on-request"),
            "hot-switch must keep Codex approval policy"
        );
        assert_eq!(
            parsed_live.get("sandbox_mode").and_then(|v| v.as_str()),
            Some("workspace-write"),
            "hot-switch must keep Codex sandbox mode"
        );
        assert_eq!(
            parsed_live
                .get("workspace_write")
                .and_then(|v| v.get("network_access"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "hot-switch must keep Codex workspace-write options"
        );
        assert_eq!(
            parsed_live
                .get("projects")
                .and_then(|v| v.get("C:/work"))
                .and_then(|v| v.get("trust_level"))
                .and_then(|v| v.as_str()),
            Some("trusted"),
            "hot-switch must keep Codex project trust entries"
        );
        assert_eq!(
            live.get("auth")
                .and_then(|auth| auth.get("OPENAI_API_KEY"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read updated live backup")
            .expect("backup after hot switch");
        let backup_value: Value =
            serde_json::from_str(&backup.original_config).expect("parse updated backup");
        let backup_config = backup_value
            .get("config")
            .and_then(|v| v.as_str())
            .expect("backup config string");
        let parsed_backup: toml::Value =
            toml::from_str(backup_config).expect("parse updated backup config");
        assert_eq!(
            parsed_backup
                .get("approval_policy")
                .and_then(|v| v.as_str()),
            Some("on-request"),
            "hot-switch backup must preserve approval policy for later restore"
        );
        assert_eq!(
            parsed_backup
                .get("workspace_write")
                .and_then(|v| v.get("network_access"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "hot-switch backup must preserve workspace-write config for later restore"
        );
    }

    #[tokio::test]
    #[serial]
    async fn update_live_backup_from_provider_keeps_new_codex_mcp_entries_on_conflict() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&json!({
                "auth": {
                    "OPENAI_API_KEY": "old-token"
                },
                "config": r#"[mcp_servers.shared]
command = "old-command"

[mcp_servers.legacy]
command = "legacy-command"
"#
            }))
            .expect("serialize seed backup"),
        )
        .await
        .expect("seed live backup");

        let provider = Provider::with_id(
            "p2".to_string(),
            "P2".to_string(),
            json!({
                "auth": {
                    "OPENAI_API_KEY": "new-token"
                },
                "config": r#"[mcp_servers.shared]
command = "new-command"

[mcp_servers.latest]
command = "latest-command"
"#
            }),
            None,
        );

        service
            .update_live_backup_from_provider("codex", &provider)
            .await
            .expect("update live backup");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("get live backup")
            .expect("backup exists");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse backup json");
        let config = stored
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config string");
        let parsed: toml::Value = toml::from_str(config).expect("parse merged codex config");

        let mcp_servers = parsed
            .get("mcp_servers")
            .expect("mcp_servers should be present");
        assert_eq!(
            mcp_servers
                .get("shared")
                .and_then(|v| v.get("command"))
                .and_then(|v| v.as_str()),
            Some("new-command"),
            "new provider/common-config MCP definition should win on conflict"
        );
        assert_eq!(
            mcp_servers
                .get("legacy")
                .and_then(|v| v.get("command"))
                .and_then(|v| v.as_str()),
            Some("legacy-command"),
            "backup-only MCP entries should still be preserved"
        );
        assert_eq!(
            mcp_servers
                .get("latest")
                .and_then(|v| v.get("command"))
                .and_then(|v| v.as_str()),
            Some("latest-command"),
            "new MCP entries should remain in the restore backup"
        );
    }

    #[tokio::test]
    #[serial]
    async fn provider_switch_with_restored_codex_backup_refreshes_catalog_and_common_config() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());

        db.set_config_snippet(
            "codex",
            Some(
                r#"[mcp_servers.shared]
command = "shared-command"
"#
                .to_string(),
            ),
        )
        .expect("set common config snippet");

        let proxy_config = ProxyConfig {
            listen_port: 0,
            ..Default::default()
        };
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        let config_a = r#"model_provider = "provider-a"
model = "model-a"

[model_providers.provider-a]
name = "ProviderA"
base_url = "https://provider-a.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let config_b = r#"model_provider = "provider-b"
model = "model-b"

[model_providers.provider-b]
name = "ProviderB"
base_url = "https://provider-b.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let provider_a = Provider::with_id(
            "a".to_string(),
            "ProviderA".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": config_a,
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        let mut provider_b = Provider::with_id(
            "b".to_string(),
            "ProviderB".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": config_b,
                "modelCatalog": { "models": [{ "model": "model-b" }] }
            }),
            None,
        );
        provider_b.meta = Some(ProviderMeta {
            common_config_enabled: Some(true),
            ..Default::default()
        });

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");

        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed live codex config");
        assert!(
            !state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "seeded live config should not be proxy-taken-over"
        );

        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize backup"),
        )
        .await
        .expect("seed restored backup");

        crate::services::provider::ProviderService::switch(&state, AppType::Codex, "b")
            .expect("provider switch to provider b");
        state.proxy_service.stop().await.expect("stop proxy server");

        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        assert!(
            catalog_path.exists(),
            "cc-switch-model-catalog.json must be created on provider switch"
        );
        let catalog_text = std::fs::read_to_string(&catalog_path).expect("read catalog json");
        let catalog: serde_json::Value =
            serde_json::from_str(&catalog_text).expect("parse catalog json");
        let slugs: Vec<&str> = catalog
            .get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.get("slug").and_then(|s| s.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            slugs.contains(&"model-b"),
            "catalog must contain provider B's model after switch; got: {slugs:?}"
        );
        assert!(
            !slugs.contains(&"model-a"),
            "catalog must not contain stale provider A model after switch; got: {slugs:?}"
        );

        let config_path = crate::codex_config::get_codex_config_path();
        let config_text = std::fs::read_to_string(&config_path).expect("read config.toml");
        assert!(
            config_text.contains("model_catalog_json"),
            "config.toml must reference model_catalog_json after switch"
        );
        assert!(
            config_text.contains("[mcp_servers.shared]"),
            "config.toml must keep common config after switch"
        );
        assert!(
            config_text.contains(r#"command = "shared-command""#),
            "config.toml must include common config content after switch"
        );
    }

    /// 回归测试：DeepSeek 这类 Chat Completions-only Codex provider 不能直接写进
    /// Codex live config，否则 Codex 会拼出 `https://api.deepseek.com/responses`
    /// 并 404。同步 UI 切换入口必须自动启用本地接管，同时把 DeepSeek 的模型目录
    /// 写入 `model_catalog_json`，避免 Codex 前端只显示“自定义”。
    #[test]
    #[serial]
    fn switching_codex_deepseek_from_sync_command_keeps_catalog_and_proxy_mapping() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        tauri::async_runtime::block_on(use_ephemeral_proxy_port(&db));

        let openai_config = r#"model_provider = "openai"
model = "gpt-5.4-mini"

[model_providers.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let mut openai = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "auth": {},
                "config": openai_config,
                "modelCatalog": { "models": [{ "model": "gpt-5.4-mini" }] }
            }),
            None,
        );
        openai.category = Some("official".to_string());

        let deepseek_config = r#"model_provider = "deepseek"
model = "deepseek-v4-flash"
model_context_window = 1000000

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "responses"
requires_openai_auth = true
supports_websockets = false
"#;
        let mut deepseek = Provider::with_id(
            "codex-deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "deepseek-key" },
                "config": deepseek_config,
                "modelCatalog": {
                    "models": [
                        { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash", "contextWindow": 1000000 },
                        { "model": "deepseek-v4-pro", "displayName": "DeepSeek V4 Pro", "contextWindow": 1000000 }
                    ]
                }
            }),
            None,
        );
        deepseek.category = Some("custom".to_string());
        deepseek.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        db.save_provider("codex", &openai).expect("save openai");
        db.save_provider("codex", &deepseek).expect("save deepseek");
        db.set_current_provider("codex", "codex-official")
            .expect("set current openai");
        crate::settings::set_current_provider(&AppType::Codex, Some("codex-official"))
            .expect("set local current openai");
        crate::codex_config::write_codex_live_config_atomic(Some(openai_config))
            .expect("seed openai live config");

        // This regression promises to preserve the OAuth account facade, so seed
        // actual login material rather than relying on a stale true flag alone.
        write_json_file(
            &crate::codex_config::get_codex_auth_path(),
            &json!({"auth_mode":"chatgpt", "tokens":{"access_token":"fixture-oauth"}}),
        )
        .expect("seed OAuth account");

        crate::services::provider::ProviderService::switch(
            &state,
            AppType::Codex,
            "codex-deepseek",
        )
        .expect("sync provider switch should enable proxy takeover");

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read Codex live config");
        assert!(
            live_config.contains("base_url = \"http://127.0.0.1:")
                && live_config.contains("http://127.0.0.1:")
                && live_config.contains("/v1"),
            "DeepSeek live config must point Codex at the local proxy, got:\n{live_config}"
        );
        assert!(
            live_config.contains("model_provider = \"custom\"")
                && live_config.contains("supports_websockets = false")
                && live_config.contains("requires_openai_auth = true"),
            "Codex should use the local custom Responses provider facade while keeping OAuth account state visible, got:\n{live_config}"
        );
        assert!(
            live_config.contains("model_catalog_json"),
            "DeepSeek takeover must keep a model_catalog_json pointer, got:\n{live_config}"
        );
        assert!(
            live_config.contains("experimental_bearer_token = \"PROXY_MANAGED\""),
            "Codex OAuth visibility must not replace the local proxy bearer token, got:\n{live_config}"
        );
        assert!(
            !live_config.contains("https://api.deepseek.com"),
            "DeepSeek upstream URL must stay behind the proxy during takeover, got:\n{live_config}"
        );

        let catalog_text =
            std::fs::read_to_string(crate::codex_config::get_codex_model_catalog_path())
                .expect("read generated catalog");
        let catalog: Value = serde_json::from_str(&catalog_text).expect("parse catalog");
        let slugs: Vec<&str> = catalog
            .get("models")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| model.get("slug").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            slugs.contains(&"deepseek-v4-flash") && slugs.contains(&"deepseek-v4-pro"),
            "generated catalog must expose all DeepSeek models, got: {slugs:?}"
        );

        tauri::async_runtime::block_on(async {
            state.proxy_service.stop().await.expect("stop proxy server");
        });
    }

    #[tokio::test]
    #[serial]
    async fn provider_switch_with_restored_codex_backup_rejects_unreadable_live_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());

        let proxy_config = ProxyConfig {
            listen_port: 0,
            ..Default::default()
        };
        db.update_proxy_config(proxy_config)
            .await
            .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        let config_a = r#"model_provider = "provider-a"
model = "model-a"

[model_providers.provider-a]
name = "ProviderA"
base_url = "https://provider-a.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let config_b = r#"model_provider = "provider-b"
model = "model-b"

[model_providers.provider-b]
name = "ProviderB"
base_url = "https://provider-b.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

        let provider_a = Provider::with_id(
            "a".to_string(),
            "ProviderA".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": config_a,
                "modelCatalog": { "models": [{ "model": "model-a" }] }
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "ProviderB".to_string(),
            serde_json::json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": config_b,
                "modelCatalog": { "models": [{ "model": "model-b" }] }
            }),
            None,
        );

        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");

        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed live codex config");
        assert!(
            !state
                .proxy_service
                .detect_takeover_in_live_config_for_app(&AppType::Codex),
            "seeded live config should not be proxy-taken-over"
        );

        let backup_before =
            serde_json::to_string(&provider_a.settings_config).expect("serialize backup");
        db.save_live_backup("codex", &backup_before)
            .await
            .expect("seed restored backup");

        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        if catalog_path.exists() {
            std::fs::remove_file(&catalog_path).expect("remove catalog file");
        }
        std::fs::create_dir_all(&catalog_path).expect("turn catalog path into directory");
        let live_before = state
            .proxy_service
            .read_codex_live()
            .expect("read original live config");

        let err = crate::services::provider::ProviderService::switch(&state, AppType::Codex, "b")
            .expect_err("provider switch should fail when the live catalog cannot be backed up");
        state.proxy_service.stop().await.expect("stop proxy server");

        let resolved_catalog_path =
            std::fs::canonicalize(&catalog_path).expect("resolve obstructed catalog path");
        let expected_cause = format!(
            "读取 Codex Live 模型目录备份失败: IO 错误: {}:",
            resolved_catalog_path.display()
        );
        assert!(
            matches!(&err, crate::error::AppError::Message(message)
                if message.contains(&expected_cause)),
            "switch should surface the backup read failure for the obstructed catalog, got: {err}"
        );
        assert_eq!(
            state
                .proxy_service
                .read_codex_live()
                .expect("read live config after failure"),
            live_before,
        );
        assert_eq!(
            db.get_live_backup("codex")
                .await
                .expect("read saved backup after failure")
                .expect("retain the original backup")
                .original_config,
            backup_before,
        );
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider in database")
                .as_deref(),
            Some("a"),
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Codex).as_deref(),
            Some("a"),
        );
    }

    /// Regression: switching the Codex backup official provider while proxy takeover
    /// is active must leave takeover mode instead of hot-switching through the
    /// local router. The written live config should keep user/project sections but
    /// clear CC Switch router fields so Codex returns to its official defaults.
    #[tokio::test]
    #[serial]
    async fn codex_switch_to_official_during_takeover_exits_proxy_and_cleans_router_fields() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        seed_codex_model_template();

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());

        let router_config = r#"model_provider = "router"
model = "deepseek-v4-flash"
model_catalog_json = "cc-switch-model-catalog.json"

[model_providers.router]
name = "Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let mut router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "router-key" },
                "config": router_config,
                "modelCatalog": { "models": [{ "model": "deepseek-v4-flash" }] }
            }),
            None,
        );
        router.category = Some("custom".to_string());

        let mut official = Provider::with_id(
            "official-backup".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "auth": {
                    "auth_mode": "chatgpt",
                    "tokens": { "refresh_token": "stale-db-refresh-token" }
                },
                "config": ""
            }),
            None,
        );
        official.category = Some("official".to_string());

        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official)
            .expect("save official backup");
        db.set_current_provider("codex", "router")
            .expect("set current router");
        crate::settings::set_current_provider(&AppType::Codex, Some("router"))
            .expect("set local current router");

        let live_before_takeover = r#"approval_policy = "on-request"
model_provider = "router"
model = "deepseek-v4-flash"
model_catalog_json = "cc-switch-model-catalog.json"

[projects."C:/work"]
trust_level = "trusted"

[model_providers.router]
name = "Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;
        let backup_json = serde_json::to_string(&json!({
            "auth": {
                "auth_mode": "chatgpt",
                "tokens": { "refresh_token": "current-live-refresh-token" }
            },
            "config": live_before_takeover,
        }))
        .expect("serialize live backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        let mut proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("get codex proxy config");
        proxy_config.enabled = true;
        db.update_proxy_config_for_app(proxy_config)
            .await
            .expect("enable codex takeover flag");

        crate::services::provider::ProviderService::switch(
            &state,
            AppType::Codex,
            "official-backup",
        )
        .expect("switch to official backup");

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::Codex)
                .expect("effective current"),
            Some("official-backup".to_string())
        );
        assert!(
            db.get_live_backup("codex")
                .await
                .expect("read live backup")
                .is_none(),
            "official switch should clear takeover backup"
        );
        assert!(
            !db.get_proxy_config_for_app("codex")
                .await
                .expect("read proxy config")
                .enabled,
            "official switch should disable Codex takeover"
        );

        let live = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored official live config");
        assert!(live.contains("approval_policy"));
        assert!(live.contains("[projects.\"C:/work\"]"));
        assert!(!live.contains("model_provider"));
        assert!(!live.contains("model_catalog_json"));
        assert!(!live.contains("127.0.0.1:15721"));

        let auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth.json");
        assert_eq!(
            auth.get("tokens")
                .and_then(|tokens| tokens.get("refresh_token"))
                .and_then(|token| token.as_str()),
            Some("current-live-refresh-token"),
            "official switch after takeover must preserve the restored live OAuth login instead of overwriting it with the stale DB provider snapshot"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_direct_live_write_rolls_back_when_provider_commit_fails() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        db.update_proxy_config(ProxyConfig {
            listen_port: 0,
            ..Default::default()
        })
        .await
        .expect("set test proxy config");
        state
            .proxy_service
            .start()
            .await
            .expect("start proxy server");

        let provider_a = Provider::with_id(
            "a".to_string(),
            "Provider A".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "key-a" },
                "config": "model_provider = \"provider-a\"\nmodel = \"model-a\"\n\n[model_providers.provider-a]\nname = \"Provider A\"\nbase_url = \"https://a.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n"
            }),
            None,
        );
        let provider_b = Provider::with_id(
            "b".to_string(),
            "Provider B".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "key-b" },
                "config": "model_provider = \"provider-b\"\nmodel = \"model-b\"\n\n[model_providers.provider-b]\nname = \"Provider B\"\nbase_url = \"https://b.example/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = true\n"
            }),
            None,
        );
        db.save_provider("codex", &provider_a)
            .expect("save provider a");
        db.save_provider("codex", &provider_b)
            .expect("save provider b");
        db.set_current_provider("codex", "a")
            .expect("set current provider a");
        crate::settings::set_current_provider(&AppType::Codex, Some("a"))
            .expect("set local current provider a");
        state
            .proxy_service
            .write_codex_live_for_provider(&provider_a.settings_config, Some(&provider_a))
            .expect("seed direct live config");
        db.save_live_backup(
            "codex",
            &serde_json::to_string(&provider_a.settings_config).expect("serialize backup"),
        )
        .await
        .expect("seed restored backup");
        let original_live = state
            .proxy_service
            .read_codex_live()
            .expect("read original live config");

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER reject_codex_current_update
                 BEFORE UPDATE OF is_current ON providers
                 WHEN NEW.app_type = 'codex'
                 BEGIN
                   SELECT RAISE(ABORT, 'forced current-provider commit failure');
                 END;",
            )
            .expect("install failure trigger");
        }

        let error = crate::services::provider::ProviderService::switch(&state, AppType::Codex, "b")
            .expect_err("database commit should fail");
        state.proxy_service.stop().await.expect("stop proxy server");

        assert!(error
            .to_string()
            .contains("forced current-provider commit failure"));
        assert_eq!(
            state
                .proxy_service
                .read_codex_live()
                .expect("read rolled-back live config"),
            original_live,
            "commit failure must restore the exact direct Live snapshot"
        );
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current provider")
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Codex).as_deref(),
            Some("a")
        );
    }

    #[test]
    #[serial]
    fn codex_takeover_without_loaded_provider_preserves_snapshot_catalog_cache_and_agents() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let codex_dir = crate::codex_config::get_codex_config_dir();
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let cache_path = codex_dir.join("models_cache.json");
        let backup_path = codex_dir.join("models_cache.cc-switch-backup.json");
        let catalog = json!({"models": [{"slug": "snapshot-model"}]});
        let cache = json!({
            "etag": "cc-switch-model-catalog", "client_version": "0.140.0",
            "ccSwitchModelProvider": "codex_model_router_v2",
            "models": [{"slug": "snapshot-model"}]
        });
        let backup = json!({"etag": "official-cache", "models": [{"slug": "official-only"}]});
        write_json_file(&catalog_path, &catalog).expect("seed snapshot catalog");
        write_json_file(&cache_path, &cache).expect("seed managed cache");
        write_json_file(&backup_path, &backup).expect("seed official backup");
        let agent_path = crate::codex_config::get_codex_agents_dir().join("snapshot-role.toml");
        let agent = "# Managed by CCSwitchMulti. Do not edit this file by hand.\n\
            name = \"snapshot-role\"\nmodel = \"snapshot-model\"\n\
            model_provider = \"codex_model_router_v2\"\n";
        crate::config::write_text_file(&agent_path, agent).expect("seed managed agent");
        let pointer = catalog_path.to_string_lossy().replace('\\', "/");
        let snapshot_config = format!(
            "model_provider = \"codex_model_router_v2\"\nmodel_catalog_json = \"{pointer}\"\nmodel_context_window = 128000\nmodel_auto_compact_token_limit = 96000\n"
        );
        let snapshot = json!({
            "auth": {"OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER},
            "config": snapshot_config
        });

        service
            .write_codex_takeover_live_for_provider(&snapshot, None)
            .expect("preserve snapshot when its Provider is unavailable");
        let written =
            std::fs::read_to_string(crate::codex_config::get_codex_config_path()).unwrap();
        let doc: toml::Value = written.parse().unwrap();
        assert_eq!(doc["model_context_window"].as_integer(), Some(128000));
        assert_eq!(
            doc["model_auto_compact_token_limit"].as_integer(),
            Some(96000)
        );

        let live_config = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read snapshot config");
        let document: toml::Value = toml::from_str(&live_config).expect("parse snapshot config");
        assert_eq!(
            document["model_catalog_json"].as_str(),
            Some(pointer.as_str())
        );
        assert_eq!(read_json_file::<Value>(&catalog_path).unwrap(), catalog);
        assert_eq!(read_json_file::<Value>(&cache_path).unwrap(), cache);
        assert_eq!(read_json_file::<Value>(&backup_path).unwrap(), backup);
        assert_eq!(std::fs::read_to_string(&agent_path).unwrap(), agent);
    }

    /// Regression: turning proxy takeover off restores Live from the backup. The
    /// backup snapshot is `read_codex_live_settings()` output (`{auth, config}`,
    /// never an inline `modelCatalog`). The restore must NOT route the config
    /// through catalog projection, which would see no specs and strip the
    /// `model_catalog_json` pointer — silently dropping the user's Codex model
    /// mapping from Live even though the DB SSOT still holds it.
    #[tokio::test]
    #[serial]
    async fn codex_restore_from_backup_preserves_model_catalog_pointer() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Pre-takeover Live state: config.toml points at the cc-switch generated
        // catalog file, and that file exists on disk (takeover never touches it).
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        if let Some(parent) = catalog_path.parent() {
            std::fs::create_dir_all(parent).expect("create codex dir");
        }
        std::fs::write(
            &catalog_path,
            r#"{"models":[{"slug":"deepseek-v4-flash"}]}"#,
        )
        .expect("seed generated catalog file");

        let pointer = catalog_path.to_string_lossy().replace('\\', "/");
        let backup_config = format!(
            "model_provider = \"custom\"\n\
             model = \"deepseek-v4-flash\"\n\
             model_catalog_json = \"{pointer}\"\n\n\
             [model_providers.custom]\n\
             name = \"DeepSeek\"\n\
             base_url = \"https://api.deepseek.example/v1\"\n\
             wire_api = \"responses\"\n"
        );
        let backup_json = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "deepseek-key" },
            "config": backup_config,
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        // Turning takeover off restores Live from this backup.
        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_catalog_json"),
            "restore must preserve the model_catalog_json pointer, got:\n{restored}"
        );
        assert!(
            restored.contains(pointer.as_str()),
            "restored pointer must still reference the cc-switch generated catalog file"
        );
    }

    fn codex_bound_backup_fixture(model: &str, revision: &str) -> (String, Value) {
        let pointer = crate::codex_config::get_codex_model_catalog_path();
        let pointer = pointer.to_string_lossy().replace('\\', "/");
        let config = format!(
            "model_provider = \"custom\"\n\
             model = \"{model}\"\n\
             model_catalog_json = \"{pointer}\" # ccswitch-model-catalog-revision: {revision}\n\
             [model_providers.custom]\n\
             name = \"Custom\"\n\
             base_url = \"https://codex-backup.example/v1\"\n\
             wire_api = \"responses\"\n"
        );
        let catalog = json!({
            "ccSwitchModelProvider": "custom",
            "ccSwitchModelCatalogRevision": revision,
            "models": [{"slug": model, "base_instructions": "Test instructions"}],
        });
        (config, catalog)
    }

    #[tokio::test]
    #[serial]
    async fn codex_raw_backup_restores_bound_catalog_after_same_key_switch() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let cache_path = crate::codex_config::get_codex_models_cache_path();
        let config_path = crate::codex_config::get_codex_config_path();
        let revision_a = format!("sha256-{}", "a".repeat(64));
        let revision_b = format!("sha256-{}", "b".repeat(64));
        let (original_config, original_catalog) =
            codex_bound_backup_fixture("original-model", &revision_a);
        let original_config = format!(
            "disable_response_storage = true\n{original_config}\n[history]\npersistence = \"none\"\n"
        );
        let (next_config, next_catalog) = codex_bound_backup_fixture("next-model", &revision_b);

        crate::config::write_text_file(&config_path, &original_config).expect("seed live config");
        write_json_file(&catalog_path, &original_catalog).expect("seed live model catalog");
        service
            .backup_live_config_strict(&AppType::Codex)
            .await
            .expect("capture live backup");
        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read live backup")
            .expect("live backup exists");
        let backup: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert_eq!(backup[CODEX_BACKUP_CATALOG_SNAPSHOT], original_catalog);

        crate::config::write_text_file(&config_path, &next_config).expect("replace live config");
        write_json_file(&catalog_path, &next_catalog).expect("overwrite shared model catalog");
        let mut next_cache = next_catalog;
        next_cache["etag"] = json!("cc-switch-model-catalog");
        next_cache["client_version"] = json!("0.140.0");
        write_json_file(&cache_path, &next_cache).expect("overwrite shared model cache");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore raw backup");
        let restored = std::fs::read_to_string(&config_path).expect("read restored config");
        let restored_doc = restored
            .parse::<toml_edit::DocumentMut>()
            .expect("parse restored config");
        assert!(!restored_doc.contains_key("disable_response_storage"));
        assert_eq!(
            restored_doc["history"]["persistence"].as_str(),
            Some("none")
        );
        assert_eq!(
            crate::codex_config::codex_model_catalog_revision_from_config(&restored).as_deref(),
            Some(revision_a.as_str())
        );
        assert_eq!(
            read_json_file::<Value>(&catalog_path).expect("read restored catalog"),
            original_catalog
        );
        let cache: Value = read_json_file(&cache_path).expect("read restored cache");
        assert_eq!(cache["etag"], "cc-switch-model-catalog");
        assert_eq!(cache["ccSwitchModelCatalogRevision"], revision_a.as_str());
        let cached_models = cache["models"].as_array().expect("cache model rows");
        assert!(cached_models
            .iter()
            .any(|model| model["slug"] == "original-model"));
        assert!(cached_models
            .iter()
            .all(|model| model["slug"] != "next-model"));
    }

    #[tokio::test]
    #[serial]
    async fn codex_hot_switch_rollback_restores_exact_config_and_bound_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db);
        let config_path = crate::codex_config::get_codex_config_path();
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let old_revision = format!("sha256-{}", "a".repeat(64));
        let new_revision = format!("sha256-{}", "b".repeat(64));
        let (old_config, old_catalog) = codex_bound_backup_fixture("old-model", &old_revision);
        let old_config = format!(
            "# pre-switch config\ndisable_response_storage  =  true # keep on rollback\n\n{old_config}"
        );
        let (new_config, new_catalog) = codex_bound_backup_fixture("new-model", &new_revision);
        crate::config::write_text_file(&config_path, &new_config).expect("seed switched config");
        write_json_file(&catalog_path, &new_catalog).expect("seed switched catalog");
        let mut previous_live = json!({ "config": old_config, "auth": {} });
        previous_live[CODEX_BACKUP_CATALOG_SNAPSHOT] = old_catalog.clone();

        service
            .rollback_hot_switch_preparation(
                &AppType::Codex,
                None,
                None,
                true,
                false,
                Some(&previous_live),
            )
            .await;

        assert_eq!(
            std::fs::read(&config_path).expect("read rolled-back config"),
            old_config.as_bytes()
        );
        assert_eq!(
            read_json_file::<Value>(&catalog_path).expect("read rolled-back catalog"),
            old_catalog
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_raw_backup_rejects_bound_catalog_from_another_revision() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let config_path = crate::codex_config::get_codex_config_path();
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        let revision_a = format!("sha256-{}", "a".repeat(64));
        let revision_b = format!("sha256-{}", "b".repeat(64));
        let (old_config, _) = codex_bound_backup_fixture("old-model", &revision_a);
        let (new_config, new_catalog) = codex_bound_backup_fixture("new-model", &revision_b);
        crate::config::write_text_file(&config_path, &old_config).expect("seed old live config");
        write_json_file(&catalog_path, &new_catalog).expect("publish different live catalog");

        assert!(service
            .backup_live_config_strict(&AppType::Codex)
            .await
            .is_err());
        assert!(db
            .get_live_backup("codex")
            .await
            .expect("read backup")
            .is_none());

        crate::config::write_text_file(&config_path, &new_config).expect("commit new live config");
        let mut invalid = json!({"config": old_config, "auth": {}});
        invalid[CODEX_BACKUP_CATALOG_SNAPSHOT] = new_catalog.clone();
        assert!(service.write_codex_live_snapshot(&invalid, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("read current config"),
            new_config
        );
        assert_eq!(
            read_json_file::<Value>(&catalog_path).expect("read current catalog"),
            new_catalog
        );
    }

    /// Regression: a hot-switch during takeover rebuilds the backup from the DB
    /// provider (`update_live_backup_from_provider`), so the backup carries an
    /// inline `modelCatalog` (DB SSOT) but a `config.toml` text WITHOUT a
    /// `model_catalog_json` pointer. Restoring that backup must project the
    /// inline catalog — (re)generating both the catalog file and the pointer —
    /// or the Codex model mapping vanishes from Live after takeover-off.
    #[tokio::test]
    #[serial]
    async fn codex_restore_from_backup_projects_inline_model_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Catalog projection needs a model template; seed `models_cache.json`
        // with the template slug so we don't depend on the `codex` CLI.
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5"}]}"#,
        )
        .expect("seed models_cache template");

        // Provider-rebuilt backup shape: inline modelCatalog, pointer-less config.
        let backup_json = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "deepseek-key" },
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-flash\"\n\n[model_providers.custom]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash", "contextWindow": 1_000_000 }
                ]
            }
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        let catalog_path = crate::codex_config::get_codex_model_catalog_path();
        assert!(
            restored.contains("model_catalog_json"),
            "restore must (re)generate the model_catalog_json pointer from inline catalog, got:\n{restored}"
        );
        assert!(
            catalog_path.exists(),
            "restore must generate the cc-switch catalog file on disk"
        );
        let catalog: Value = serde_json::from_str(
            &std::fs::read_to_string(&catalog_path).expect("read generated catalog"),
        )
        .expect("parse generated catalog");
        let slugs: Vec<&str> = catalog
            .get("models")
            .and_then(|m| m.as_array())
            .expect("catalog models")
            .iter()
            .filter_map(|m| m.get("slug").and_then(|s| s.as_str()))
            .collect();
        assert!(
            slugs.contains(&"deepseek-v4-flash"),
            "generated catalog must contain the inline model, got slugs: {slugs:?}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_inline_backup_catalog_matches_the_restored_native_provider() {
        let _home = TempHome::new();
        crate::settings::reload_settings().unwrap();
        let db = Arc::new(Database::memory().unwrap());
        let service = ProxyService::new(db.clone());
        let oauth = json!({"auth_mode": "chatgpt", "tokens": {"access_token": "fixture-login"}});
        crate::codex_config::write_codex_live_atomic(
            &oauth,
            Some("model_provider = \"custom\"\n[desktop]\nshow_notifications = false\n"),
        )
        .unwrap();
        let cache_path = crate::codex_config::get_codex_models_cache_path();
        write_json_file(
            &cache_path,
            &json!({"client_version": "0.140.0", "models": [{
                "slug": "gpt-5.5", "base_instructions": "fixture instructions"
            }]}),
        )
        .unwrap();

        let backup = json!({
            "auth": {"OPENAI_API_KEY": "fixture-key"},
            "config": concat!(
                "model_provider = \"openai\"\nmodel = \"backup-model\"\n",
                "[model_providers.openai]\n",
                "name = \"Legacy gateway\"\nbase_url = \"https://legacy.example/v1\"\n",
                "wire_api = \"responses\"\nrequires_openai_auth = true\n"
            ),
            "modelCatalog": {"models": [{"model": "backup-model"}]}
        });
        db.save_live_backup("codex", &backup.to_string())
            .await
            .unwrap();

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .unwrap();

        let restored = crate::codex_config::read_codex_config_text().unwrap();
        let config: toml::Value = restored.parse().unwrap();
        assert_eq!(config["model_provider"].as_str(), Some("cc-switch"));
        assert_eq!(
            config["desktop"]["show_notifications"].as_bool(),
            Some(false)
        );
        let catalog = crate::codex_config::read_codex_model_catalog_snapshot(&restored)
            .expect("catalog must match the restored provider and revision")
            .expect("restored catalog");
        let cache: Value = read_json_file(&cache_path).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "backup-model");
        assert_eq!(cache["ccSwitchModelProvider"], "cc-switch");
        assert_eq!(
            cache["ccSwitchModelCatalogRevision"],
            catalog["ccSwitchModelCatalogRevision"]
        );
        let written_auth: Value =
            read_json_file(&crate::codex_config::get_codex_auth_path()).unwrap();
        assert_eq!(written_auth, oauth);
    }

    /// Regression: a provider-rebuilt backup can pair an inline `modelCatalog`
    /// with EMPTY `auth.json` (`{}`) — the bearer-token / Mobile-compat shape
    /// where the API key lives in the config's `experimental_bearer_token`. The
    /// empty-auth restore branch deletes `auth.json` and writes config raw; it
    /// must still project the inline catalog (decision is orthogonal to auth), or
    /// the model mapping vanishes on takeover-off for this provider shape.
    #[tokio::test]
    #[serial]
    async fn codex_restore_empty_auth_backup_still_projects_inline_catalog() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5"}]}"#,
        )
        .expect("seed models_cache template");

        // Empty auth.json + key carried in config.toml's experimental_bearer_token,
        // plus the inline modelCatalog (DB SSOT).
        let backup_json = serde_json::to_string(&json!({
            "auth": {},
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-flash\"\n\n[model_providers.custom]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.example/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-deepseek\"\n",
            "modelCatalog": {
                "models": [ { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" } ]
            }
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_catalog_json"),
            "empty-auth restore must still project the inline catalog pointer, got:\n{restored}"
        );
        assert!(
            crate::codex_config::get_codex_model_catalog_path().exists(),
            "empty-auth restore must generate the cc-switch catalog file"
        );
        assert!(
            !crate::codex_config::get_codex_auth_path().exists(),
            "empty-auth restore must delete auth.json rather than write an empty one"
        );
    }

    /// 回归：Codex Desktop 的 app 登录态在 live `auth.json` 中维护。
    ///
    /// 如果 CCSwitchMulti 崩溃、系统重启，或 Codex Desktop 先于 CCSwitchMulti 启动，
    /// 恢复旧接管备份时不能用空 auth 备份删除当前 live OAuth 登录，否则用户会看到
    /// Codex app 需要重新登录。配置仍应从备份恢复，模型目录也要照常投影。
    #[tokio::test]
    #[serial]
    async fn codex_restore_empty_auth_backup_preserves_current_live_oauth_login() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5.5"}]}"#,
        )
        .expect("seed models_cache template");
        let live_oauth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "acct-live",
                "access_token": "live-access",
                "refresh_token": "live-refresh"
            }
        });
        crate::config::write_json_file(&crate::codex_config::get_codex_auth_path(), &live_oauth)
            .expect("seed live OAuth auth");

        let backup_json = serde_json::to_string(&json!({
            "auth": {},
            "config": "model_provider = \"custom\"\nmodel = \"deepseek-v4-flash\"\n\n[model_providers.custom]\nname = \"DeepSeek\"\nbase_url = \"https://api.deepseek.example/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-deepseek\"\n",
            "modelCatalog": {
                "models": [ { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" } ]
            }
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth.json");
        assert_eq!(
            restored_auth, live_oauth,
            "restore must preserve current Codex Desktop OAuth login material"
        );
        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_catalog_json"),
            "restore must still project the inline catalog pointer, got:\n{restored}"
        );
        assert!(
            restored.contains("experimental_bearer_token = \"sk-deepseek\""),
            "restore must keep provider bearer token in config.toml, got:\n{restored}"
        );
    }

    /// 回归：接管备份里的 OAuth token 可能早于 Codex Desktop 当前 live token。
    ///
    /// 关闭接管或异常恢复不是账号切换操作；只要当前 live auth 仍有 OAuth 登录材料，
    /// 就不能把它回滚到备份里的旧 access/refresh token。
    #[tokio::test]
    #[serial]
    async fn codex_restore_stale_oauth_backup_preserves_current_live_oauth_login() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let live_oauth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "acct-live",
                "access_token": "current-access",
                "refresh_token": "current-refresh"
            }
        });
        crate::config::write_json_file(&crate::codex_config::get_codex_auth_path(), &live_oauth)
            .expect("seed live OAuth auth");

        let backup_json = serde_json::to_string(&json!({
            "auth": {
                "auth_mode": "chatgpt",
                "tokens": {
                    "account_id": "acct-live",
                    "access_token": "stale-access",
                    "refresh_token": "stale-refresh"
                }
            },
            "config": "model = \"gpt-5.5\"\nmodel_provider = \"openai\"\n"
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored_auth: Value =
            crate::config::read_json_file(&crate::codex_config::get_codex_auth_path())
                .expect("read restored auth.json");
        assert_eq!(
            restored_auth, live_oauth,
            "restore must not roll back current Codex Desktop OAuth tokens to stale backup tokens"
        );
        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("model_provider = \"openai\""),
            "restore should still apply backup config.toml, got:\n{restored}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_restore_repairs_unescaped_windows_project_key_from_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        std::fs::create_dir_all(crate::codex_config::get_codex_config_dir())
            .expect("create codex dir");
        std::fs::write(
            crate::codex_config::get_codex_config_path(),
            "model_provider = \"codex_model_router_v2\"\n",
        )
        .expect("seed live config");

        let invalid_project_config = concat!(
            "model_provider = \"openai\"\n",
            "[projects.\"C:\\Users\\sunda\\Documents\\LLMservice\"]\n",
            "trust_level = \"trusted\"\n",
        );
        let backup_json = serde_json::to_string(&json!({
            "auth": {},
            "config": invalid_project_config
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore should repair the Windows project key");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config");
        let parsed: toml::Value = toml::from_str(&restored).expect("restored config must parse");
        assert_eq!(
            parsed["projects"][r"C:\Users\sunda\Documents\LLMservice"]["trust_level"].as_str(),
            Some("trusted")
        );
    }

    /// 回归：Codex Desktop 会把编辑器和通知偏好写进用户自有 TOML 表。
    ///
    /// 恢复旧接管备份时只能替换 provider 字段，不能回滚 live 文件里较新的
    /// `[desktop]` 设置。
    #[tokio::test]
    #[serial]
    async fn codex_restore_from_backup_preserves_live_desktop_settings() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            crate::codex_config::get_codex_config_path(),
            r#"model_provider = "codex_model_router_v2"
model_catalog_json = "cc-switch-model-catalog.json"
experimental_bearer_token = "PROXY_MANAGED"

[model_providers.codex_model_router_v2]
name = "OpenAI Multi-Model Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"

[desktop]
notifications-turn-mode = "always"
reviewDelivery = "detached"
"#,
        )
        .expect("seed taken-over live config with desktop settings");

        let backup_json = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "real-token" },
            "config": "model = \"gpt-5.5\"\nmodel_provider = \"openai\"\n"
        }))
        .expect("serialize backup");
        db.save_live_backup("codex", &backup_json)
            .await
            .expect("seed old live backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Codex,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore codex live from backup");

        let restored = std::fs::read_to_string(crate::codex_config::get_codex_config_path())
            .expect("read restored config.toml");
        assert!(
            restored.contains("[desktop]"),
            "restore must keep current live desktop table, got:\n{restored}"
        );
        assert!(
            restored.contains("notifications-turn-mode = \"always\""),
            "restore must keep Codex Desktop notification preference, got:\n{restored}"
        );
        assert!(
            restored.contains("reviewDelivery = \"detached\""),
            "restore must keep Codex Desktop review delivery preference, got:\n{restored}"
        );
        assert!(
            restored.contains("model_provider = \"openai\""),
            "restore must still apply the backup/provider route, got:\n{restored}"
        );
        assert!(
            !restored.contains("http://127.0.0.1:15721"),
            "restore must remove the takeover proxy endpoint, got:\n{restored}"
        );
    }

    async fn assert_crash_recovery_preserves_current_unowned_live(
        app_type: AppType,
        current: Value,
        stale_backup: Value,
    ) {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        service
            .write_live_config_for_app(&app_type, &current)
            .expect("seed current direct live config");
        let before = service
            .read_live_config_for_app(&app_type)
            .expect("read current direct live config");
        assert!(!ProxyService::live_has_proxy_placeholder_for_app(
            &app_type, &before
        ));
        db.save_live_backup(
            app_type.as_str(),
            &serde_json::to_string(&stale_backup).expect("serialize stale backup"),
        )
        .await
        .expect("seed stale takeover backup");

        service
            .recover_from_crash()
            .await
            .expect("recover after an unclean process exit");

        assert_eq!(
            service
                .read_live_config_for_app(&app_type)
                .expect("read live after crash recovery"),
            before,
            "crash recovery must not overwrite valid current Live with an older backup"
        );
        assert!(db
            .get_live_backup(app_type.as_str())
            .await
            .expect("read retired backup")
            .is_none());
        let outcomes_path = crate::services::recovery_outcome::recovery_outcome_path();
        if let Ok(raw) = std::fs::read_to_string(outcomes_path) {
            let outcomes: Value = serde_json::from_str(&raw).expect("parse recovery outcomes");
            let preserved_app_has_restore_outcome = outcomes
                .get("outcomes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|outcome| {
                    outcome.get("operation").and_then(Value::as_str) == Some("live_config_recovery")
                        && outcome.get("kind").and_then(Value::as_str)
                            == Some("healthyBackupRestored")
                        && outcome.get("appType").and_then(Value::as_str) == Some(app_type.as_str())
                });
            assert!(
                !preserved_app_has_restore_outcome,
                "preserving current Live must not claim an older backup was restored"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_current_unowned_claude_live() {
        assert_crash_recovery_preserves_current_unowned_live(
            AppType::Claude,
            json!({
                "env": { "ANTHROPIC_BASE_URL": "https://current.example.invalid" },
                "permissions": { "allow": ["CURRENT_USER_RULE"] }
            }),
            json!({
                "env": { "ANTHROPIC_BASE_URL": "https://old.example.invalid" },
                "permissions": { "allow": ["OLD_USER_RULE"] }
            }),
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_current_unowned_codex_live() {
        assert_crash_recovery_preserves_current_unowned_live(
            AppType::Codex,
            json!({
                "auth": {},
                "config": "model = \"current-model\"\nmodel_provider = \"current-direct\"\n[model_providers.current-direct]\nname = \"Current\"\nbase_url = \"https://current.example.invalid/v1\"\nwire_api = \"responses\"\n[desktop]\nreviewDelivery = \"detached\"\n"
            }),
            json!({
                "auth": {},
                "config": "model = \"old-model\"\nmodel_provider = \"old-direct\"\n[model_providers.old-direct]\nname = \"Old\"\nbase_url = \"https://old.example.invalid/v1\"\nwire_api = \"responses\"\n"
            }),
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_current_unowned_gemini_live() {
        assert_crash_recovery_preserves_current_unowned_live(
            AppType::Gemini,
            json!({ "env": {
                "GOOGLE_GEMINI_BASE_URL": "https://current.example.invalid",
                "GEMINI_MODEL": "current-model",
                "CURRENT_USER_SETTING": "preserve"
            } }),
            json!({ "env": {
                "GOOGLE_GEMINI_BASE_URL": "https://old.example.invalid",
                "GEMINI_MODEL": "old-model"
            } }),
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_current_unowned_grok_official_live() {
        assert_crash_recovery_preserves_current_unowned_live(
            AppType::GrokBuild,
            json!({ "config": "[mcp_servers.current]\ncommand = \"current-tool\"\n" }),
            json!({ "config": "[models]\ndefault = \"old-model\"\n[model.old-model]\nmodel = \"old-model\"\nbase_url = \"https://old.example.invalid/v1\"\nenv_key = \"REDACTED_TEST_API_KEY\"\napi_backend = \"responses\"\n" }),
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_restores_backup_for_malformed_gemini_env() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let path = crate::gemini_config::get_gemini_env_path();
        std::fs::create_dir_all(path.parent().expect("Gemini env parent"))
            .expect("create Gemini config directory");
        std::fs::write(&path, "BROKEN_WITHOUT_EQUALS\n").expect("seed malformed Gemini env line");
        let backup = json!({ "env": {
            "GOOGLE_GEMINI_BASE_URL": "https://restored.example.invalid",
            "GEMINI_MODEL": "restored-model",
            "USER_SETTING": "preserve"
        } });
        db.save_live_backup(AppType::Gemini.as_str(), &backup.to_string())
            .await
            .expect("seed healthy Gemini backup");

        service
            .recover_from_crash()
            .await
            .expect("malformed Gemini env must use healthy backup recovery");

        assert_eq!(
            service
                .read_live_config_for_app(&AppType::Gemini)
                .expect("read restored Gemini Live"),
            backup,
            "a permissive env reader must not turn a malformed file into healthy current Live"
        );
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_restores_backup_for_incomplete_grok_custom_model() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let broken = "[models]\ndefault = \"missing-selected-model\"\n";
        service
            .write_live_config_for_app(&AppType::GrokBuild, &json!({ "config": broken }))
            .expect("seed syntactically valid but incomplete Grok custom config");
        let backup = json!({ "config": concat!(
            "[models]\ndefault = \"restored-model\"\n",
            "[model.restored-model]\nmodel = \"restored-model\"\n",
            "name = \"Restored\"\nbase_url = \"https://restored.example.invalid/v1\"\n",
            "env_key = \"REDACTED_TEST_API_KEY\"\napi_backend = \"responses\"\n",
            "context_window = 128000\n"
        ) });
        crate::grok_config::validate_config_toml(
            backup.get("config").and_then(Value::as_str).unwrap(),
        )
        .expect("backup must be a complete usable Grok custom config");
        db.save_live_backup(AppType::GrokBuild.as_str(), &backup.to_string())
            .await
            .expect("seed healthy Grok backup");

        service
            .recover_from_crash()
            .await
            .expect("incomplete Grok custom config must use healthy backup recovery");

        assert_eq!(
            service
                .read_live_config_for_app(&AppType::GrokBuild)
                .expect("read restored Grok Live"),
            backup,
            "valid TOML syntax alone does not make a broken selected custom model healthy"
        );
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_empty_and_comment_only_native_live() {
        for app_type in [AppType::Gemini, AppType::GrokBuild] {
            for current in ["", "# current native settings\n\n"] {
                let _home = TempHome::new();
                crate::settings::reload_settings().expect("reload settings");
                let db = Arc::new(Database::memory().expect("init db"));
                let service = ProxyService::new(db.clone());
                let (path, backup) = if app_type == AppType::Gemini {
                    (
                        crate::gemini_config::get_gemini_env_path(),
                        json!({ "env": { "GEMINI_MODEL": "old-model" } }),
                    )
                } else {
                    (
                        crate::grok_config::get_grok_config_path(),
                        json!({ "config": "[mcp_servers.old]\ncommand = \"old-tool\"\n" }),
                    )
                };
                std::fs::create_dir_all(path.parent().expect("native config parent"))
                    .expect("create native config directory");
                std::fs::write(&path, current).expect("seed valid empty native state");
                db.save_live_backup(app_type.as_str(), &backup.to_string())
                    .await
                    .expect("seed stale native backup");

                service
                    .recover_from_crash()
                    .await
                    .expect("empty and comment-only native config remains valid");

                assert_eq!(
                    std::fs::read_to_string(&path).expect("read preserved native state"),
                    current,
                    "valid empty or comment-only config must remain byte-for-byte unchanged"
                );
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_preserves_codex_auth_only_and_config_only_live() {
        for config_only in [false, true] {
            let _home = TempHome::new();
            crate::settings::reload_settings().expect("reload settings");
            let db = Arc::new(Database::memory().expect("init db"));
            let service = ProxyService::new(db.clone());
            std::fs::create_dir_all(crate::codex_config::get_codex_config_dir())
                .expect("create Codex config directory");
            let (present, missing) = if config_only {
                let config_path = crate::codex_config::get_codex_config_path();
                std::fs::write(&config_path, "model = \"current-model\"\n")
                    .expect("seed current Codex config-only state");
                (config_path, crate::codex_config::get_codex_auth_path())
            } else {
                let auth_path = crate::codex_config::get_codex_auth_path();
                crate::config::write_json_file(&auth_path, &json!({ "auth_mode": "chatgpt" }))
                    .expect("seed current Codex official auth-only state");
                (auth_path, crate::codex_config::get_codex_config_path())
            };
            let before = std::fs::read(&present).expect("read current partial Codex state");
            db.save_live_backup(
                AppType::Codex.as_str(),
                &json!({
                    "auth": {},
                    "config": "model = \"old-model\"\nmodel_provider = \"openai\"\n"
                })
                .to_string(),
            )
            .await
            .expect("seed stale Codex backup");

            service
                .recover_from_crash()
                .await
                .expect("preserve valid partial Codex state");

            assert_eq!(
                std::fs::read(&present).expect("read preserved partial Codex state"),
                before
            );
            assert!(
                !missing.exists(),
                "crash recovery must not recreate intentionally absent native Codex files"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_restores_backup_for_missing_malformed_or_taken_over_live() {
        for current in [
            None,
            Some("{ invalid-json"),
            Some(r#"{"env":{"ANTHROPIC_API_KEY":"PROXY_MANAGED"}}"#),
        ] {
            let _home = TempHome::new();
            crate::settings::reload_settings().expect("reload settings");
            let db = Arc::new(Database::memory().expect("init db"));
            let service = ProxyService::new(db.clone());
            if let Some(current) = current {
                let path = crate::config::get_claude_settings_path();
                std::fs::create_dir_all(path.parent().expect("Claude config parent"))
                    .expect("create Claude config directory");
                std::fs::write(path, current).expect("seed damaged or taken-over Live");
            }
            let backup = json!({
                "env": { "ANTHROPIC_BASE_URL": "https://restored.example.invalid" },
                "permissions": { "allow": ["RESTORED_USER_RULE"] }
            });
            db.save_live_backup(AppType::Claude.as_str(), &backup.to_string())
                .await
                .expect("seed healthy recovery backup");

            service
                .recover_from_crash()
                .await
                .expect("restore missing, malformed, or taken-over current Live");

            assert_eq!(
                service
                    .read_live_config_for_app(&AppType::Claude)
                    .expect("read restored Claude Live"),
                backup
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn explicit_restore_keeps_backup_first_semantics_for_current_unowned_live() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let current = json!({
            "env": { "ANTHROPIC_BASE_URL": "https://current.example.invalid" }
        });
        let backup = json!({
            "env": { "ANTHROPIC_BASE_URL": "https://restored.example.invalid" }
        });
        service
            .write_live_config_for_app(&AppType::Claude, &current)
            .expect("seed valid direct Live");
        db.save_live_backup(AppType::Claude.as_str(), &backup.to_string())
            .await
            .expect("seed requested restore backup");

        service
            .restore_live_config_for_app_with_policy(
                &AppType::Claude,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("explicit restore must retain backup-first behavior");

        assert_eq!(
            service
                .read_live_config_for_app(&AppType::Claude)
                .expect("read explicitly restored Claude Live"),
            backup
        );
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_restores_backup_when_current_live_shape_is_invalid() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let malformed_current = json!({
            "env": "this must be an object"
        });
        let healthy_backup = json!({
            "env": { "ANTHROPIC_BASE_URL": "https://restored.example.invalid" },
            "permissions": { "allow": ["RESTORED_USER_RULE"] }
        });
        service
            .write_live_config_for_app(&AppType::Claude, &malformed_current)
            .expect("seed malformed-shaped Claude live config");
        db.save_live_backup(
            AppType::Claude.as_str(),
            &serde_json::to_string(&healthy_backup).expect("serialize healthy backup"),
        )
        .await
        .expect("seed healthy backup");

        service
            .recover_from_crash()
            .await
            .expect("invalid current shape should fall back to backup recovery");
        assert_eq!(
            service
                .read_live_config_for_app(&AppType::Claude)
                .expect("read restored Claude live"),
            healthy_backup
        );
    }

    #[tokio::test]
    #[serial]
    async fn crash_recovery_keeps_taken_over_live_and_malformed_backup_for_retry() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");
        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let taken_over = json!({
            "env": { "ANTHROPIC_API_KEY": PROXY_TOKEN_PLACEHOLDER }
        });
        service
            .write_live_config_for_app(&AppType::Claude, &taken_over)
            .expect("seed taken-over Claude live config");
        db.save_live_backup(AppType::Claude.as_str(), "not-json")
            .await
            .expect("seed malformed backup");

        let error = service
            .recover_from_crash()
            .await
            .expect_err("malformed backup must fail closed while Live is taken over");
        assert!(error.contains("解析 claude 备份失败"));
        assert_eq!(
            service
                .read_live_config_for_app(&AppType::Claude)
                .expect("read preserved taken-over live"),
            taken_over
        );
        assert_eq!(
            db.get_live_backup(AppType::Claude.as_str())
                .await
                .expect("read retained malformed backup")
                .expect("malformed backup must remain for retry")
                .original_config,
            "not-json"
        );
    }

    /// Regression: when the backup row itself contains the proxy placeholder
    /// (a corrupted state where previous start/stop cycles saved the proxy
    /// config as the "original Live"), restore must NOT write it back to Live.
    /// It should fall through to the SSOT (current provider) path and rebuild
    /// Live from the provider DB instead.
    #[tokio::test]
    #[serial]
    async fn restore_falls_through_to_ssot_when_backup_is_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed DB with a current provider that has a real API key
        let provider = Provider::with_id(
            "p1".to_string(),
            "P1".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.minimaxi.com/anthropic",
                    "ANTHROPIC_API_KEY": "real-key-from-db"
                }
            }),
            None,
        );
        db.save_provider("claude", &provider)
            .expect("save provider");
        db.set_current_provider("claude", "p1")
            .expect("set current provider");

        // Seed backup with proxy placeholder (the corrupted state)
        let corrupted_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
            }
        }))
        .expect("serialize corrupted backup");
        db.save_live_backup("claude", &corrupted_backup)
            .await
            .expect("seed corrupted backup");

        // Seed Live with the same proxy placeholder (matches the corrupted state)
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed taken-over live file");

        // Restore: must NOT use the corrupted backup
        service
            .restore_live_config_for_app_with_policy(
                &AppType::Claude,
                LiveRestorePolicy::RestoreBackup,
            )
            .await
            .expect("restore should succeed via SSOT");

        // The backup should still be the corrupted one (we didn't touch it on this path)
        let backup_after = db
            .get_live_backup("claude")
            .await
            .expect("get backup")
            .expect("backup still exists");
        assert_eq!(
            backup_after.original_config, corrupted_backup,
            "restore must NOT overwrite the corrupted backup"
        );

        // Live should now reflect the SSOT (provider DB), NOT the proxy URL
        let restored_live = service.read_claude_live().expect("read live");
        let restored_url = restored_live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_BASE_URL"))
            .and_then(|v| v.as_str());
        assert_eq!(
            restored_url,
            Some("https://api.minimaxi.com/anthropic"),
            "Live must be rebuilt from SSOT, not from the corrupted backup"
        );
        let restored_key = restored_live
            .get("env")
            .and_then(|env| env.get("ANTHROPIC_API_KEY"))
            .and_then(|v| v.as_str());
        assert_eq!(
            restored_key,
            Some("real-key-from-db"),
            "Live must carry the real API key from the provider DB"
        );
        assert_ne!(
            restored_live
                .get("env")
                .and_then(|env| env.get("ANTHROPIC_AUTH_TOKEN"))
                .and_then(|v| v.as_str()),
            Some(PROXY_TOKEN_PLACEHOLDER),
            "Live must not still carry the proxy placeholder"
        );
    }

    /// Regression: when Live is already a proxy placeholder (a corrupted state
    /// where previous stop failed to restore), backup must NOT overwrite a
    /// previously-good backup with the proxy config. This prevents the bug
    /// where stop-then-start cycles permanently corrupt the backup.
    #[tokio::test]
    #[serial]
    async fn backup_skips_when_live_is_already_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed a GOOD backup (the "real" original Live)
        let good_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.minimaxi.com/anthropic",
                "ANTHROPIC_AUTH_TOKEN": "real-token"
            }
        }))
        .expect("serialize good backup");
        db.save_live_backup("claude", &good_backup)
            .await
            .expect("seed good backup");

        // Seed Live with proxy placeholder (the corrupted state)
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed taken-over live file");

        // Call backup_live_config_strict: must skip
        service
            .backup_live_config_strict(&AppType::Claude)
            .await
            .expect("backup should succeed (no-op when live is placeholder)");

        // The good backup must still be intact
        let backup_after = db
            .get_live_backup("claude")
            .await
            .expect("get backup")
            .expect("backup still exists");
        assert_eq!(
            backup_after.original_config, good_backup,
            "must not overwrite a good backup with a proxy placeholder"
        );
    }

    /// Regression: when ALL apps have Live=proxy-placeholder (worst-case
    /// corrupted state), the bulk `backup_live_configs` path used by
    /// `start_with_takeover` must skip every save — instead of overwriting
    /// good backups with the proxy config.
    #[tokio::test]
    #[serial]
    async fn bulk_backup_skips_all_when_live_is_proxy_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());

        // Seed good backups for all three apps
        let good_backup = serde_json::to_string(&json!({
            "env": {
                "ANTHROPIC_AUTH_TOKEN": "real-token"
            }
        }))
        .expect("serialize good backup");
        db.save_live_backup("claude", &good_backup)
            .await
            .expect("seed claude backup");

        let codex_good_backup = serde_json::to_string(&json!({
            "auth": { "OPENAI_API_KEY": "real-codex-token" }
        }))
        .expect("serialize codex good backup");
        db.save_live_backup("codex", &codex_good_backup)
            .await
            .expect("seed codex backup");

        let gemini_good_backup = serde_json::to_string(&json!({
            "env": { "GEMINI_API_KEY": "real-gemini-key" }
        }))
        .expect("serialize gemini good backup");
        db.save_live_backup("gemini", &gemini_good_backup)
            .await
            .expect("seed gemini backup");

        // Seed all three Live files with proxy placeholders
        service
            .write_claude_live(&json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": PROXY_TOKEN_PLACEHOLDER,
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:15721"
                }
            }))
            .expect("seed claude live");
        let codex_dir = crate::codex_config::get_codex_config_dir();
        std::fs::create_dir_all(&codex_dir).expect("create codex dir");
        std::fs::write(
            crate::codex_config::get_codex_config_path(),
            r#"model_provider = "custom"

[model_providers.custom]
name = "Custom"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "chat"
experimental_bearer_token = "PROXY_MANAGED"
"#,
        )
        .expect("seed codex config.toml");
        std::fs::write(
            crate::codex_config::get_codex_auth_path(),
            r#"{"OPENAI_API_KEY":"PROXY_MANAGED"}"#,
        )
        .expect("seed codex auth.json");
        let gemini_env_path = crate::gemini_config::get_gemini_env_path();
        if let Some(parent) = gemini_env_path.parent() {
            std::fs::create_dir_all(parent).expect("create gemini dir");
        }
        std::fs::write(&gemini_env_path, "GEMINI_API_KEY=PROXY_MANAGED\n")
            .expect("seed gemini env");

        // Call bulk backup: must skip all three apps
        service
            .backup_live_configs()
            .await
            .expect("bulk backup should succeed (no-op when all live are placeholders)");

        // All three good backups must still be intact
        for (app_type, original) in [
            ("claude", good_backup.as_str()),
            ("codex", codex_good_backup.as_str()),
            ("gemini", gemini_good_backup.as_str()),
        ] {
            let backup_after = db
                .get_live_backup(app_type)
                .await
                .expect("get backup")
                .expect("backup still exists");
            assert_eq!(
                backup_after.original_config, original,
                "must not overwrite good backup for {app_type} with proxy placeholder"
            );
        }
    }

    const CODEX_USER_CONFIG_WITH_NON_PROVIDER_FIELDS: &str = r#"model_provider = "custom"
model = "gpt-5.4"
approval_policy = "untrusted"

[model_providers.custom]
name = "Test Provider"
base_url = "https://provider.example/v1"
wire_api = "responses"
requires_openai_auth = true

[mcp_servers.demo]
command = "demo-command"
"#;

    const CODEX_TAKEOVER_CONFIG: &str = r#"model_provider = "custom"
model = "gpt-5.4"

[model_providers.custom]
name = "Test Provider"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
"#;

    #[tokio::test]
    #[serial]
    async fn clean_exit_keeps_the_complete_backup_when_takeover_stays_enabled() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        let user_live = json!({
            "auth": { "OPENAI_API_KEY": "user-key" },
            "config": CODEX_USER_CONFIG_WITH_NON_PROVIDER_FIELDS,
        });
        let backup_text = serde_json::to_string(&user_live).expect("serialize backup");
        db.save_live_backup("codex", &backup_text)
            .await
            .expect("seed clean backup");
        state
            .proxy_service
            .write_codex_live_verbatim(&json!({
                "auth": { "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER },
                "config": CODEX_TAKEOVER_CONFIG,
            }))
            .expect("seed takeover live");
        let mut app_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("read codex proxy config");
        app_config.enabled = true;
        db.update_proxy_config_for_app(app_config)
            .await
            .expect("enable codex takeover");

        state
            .proxy_service
            .stop_with_restore_keep_state()
            .await
            .expect("clean exit restore");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read retained backup")
            .expect("enabled takeover must retain a complete backup");
        assert_eq!(backup.original_config, backup_text);
        let restored = state
            .proxy_service
            .read_codex_live()
            .expect("read restored live");
        assert_eq!(restored, user_live);
    }

    #[tokio::test]
    #[serial]
    async fn strict_backup_rebuilds_a_missing_backup_instead_of_accepting_a_placeholder() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let state = crate::store::AppState::new(db.clone());
        let provider = Provider::with_id(
            "p1".to_string(),
            "Test Provider".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "provider-key" },
                "config": CODEX_USER_CONFIG_WITH_NON_PROVIDER_FIELDS,
            }),
            None,
        );
        db.save_provider("codex", &provider).expect("save provider");
        db.set_current_provider("codex", "p1")
            .expect("set database current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some("p1"))
            .expect("set local current provider");
        state
            .proxy_service
            .write_codex_live_verbatim(&json!({
                "auth": { "OPENAI_API_KEY": PROXY_TOKEN_PLACEHOLDER },
                "config": CODEX_TAKEOVER_CONFIG,
            }))
            .expect("seed takeover live without backup");

        state
            .proxy_service
            .backup_live_config_strict(&AppType::Codex)
            .await
            .expect("strict backup should rebuild from provider truth");

        let backup = db
            .get_live_backup("codex")
            .await
            .expect("read rebuilt backup")
            .expect("strict backup must not return success without a backup");
        let stored: Value =
            serde_json::from_str(&backup.original_config).expect("parse rebuilt backup");
        assert_ne!(
            stored
                .get("auth")
                .and_then(|auth| auth.get("OPENAI_API_KEY"))
                .and_then(Value::as_str),
            Some(PROXY_TOKEN_PLACEHOLDER)
        );
        let config = stored
            .get("config")
            .and_then(Value::as_str)
            .expect("rebuilt config");
        assert!(config.contains("approval_policy = \"untrusted\""));
        assert!(config.contains("[mcp_servers.demo]"));
    }

    fn grok_provider_config(base_url: &str, api_key: &str) -> Value {
        json!({
            "config": format!(
                "[models]\ndefault = \"grok-4.5\"\n\n[model.\"grok-4.5\"]\nmodel = \"grok-4.5\"\nbase_url = \"{base_url}\"\nname = \"Grok\"\napi_key = \"{api_key}\"\napi_backend = \"responses\"\ncontext_window = 500000\n"
            )
        })
    }

    #[tokio::test]
    #[serial]
    async fn hot_switch_grokbuild_updates_backup_and_current_provider() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let provider_a = Provider::with_id(
            "grok-a".to_string(),
            "Grok A".to_string(),
            grok_provider_config("https://a.example.com/v1", "a-key"),
            None,
        );
        let provider_b = Provider::with_id(
            "grok-b".to_string(),
            "Grok B".to_string(),
            grok_provider_config("https://b.example.com/v1", "b-key"),
            None,
        );
        db.save_provider("grokbuild", &provider_a)
            .expect("save provider a");
        db.save_provider("grokbuild", &provider_b)
            .expect("save provider b");
        db.set_current_provider("grokbuild", "grok-a")
            .expect("set db current");
        crate::settings::set_current_provider(&AppType::GrokBuild, Some("grok-a"))
            .expect("set local current");
        let mut original_settings = provider_a.settings_config.clone();
        original_settings["config"] = json!(format!(
            "{}\n[mcp_servers.demo]\ncommand = \"demo\"\n",
            original_settings["config"]
                .as_str()
                .expect("provider config")
        ));
        db.save_live_backup(
            "grokbuild",
            &serde_json::to_string(&original_settings).expect("serialize backup"),
        )
        .await
        .expect("seed backup");

        service
            .hot_switch_provider("grokbuild", "grok-b")
            .await
            .expect("hot switch Grok Build");

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::GrokBuild)
                .expect("read current")
                .as_deref(),
            Some("grok-b")
        );
        let backup = db
            .get_live_backup("grokbuild")
            .await
            .expect("read backup")
            .expect("backup exists");
        let backup: Value = serde_json::from_str(&backup.original_config).expect("parse backup");
        assert!(backup["config"]
            .as_str()
            .is_some_and(|config| config.contains("https://b.example.com/v1")));
        assert!(backup["config"]
            .as_str()
            .is_some_and(|config| config.contains("[mcp_servers.demo]")));
    }

    #[tokio::test]
    #[serial]
    async fn failed_hot_switch_grokbuild_keeps_previous_current_and_backup() {
        let _home = TempHome::new();
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("init db"));
        let service = ProxyService::new(db.clone());
        let provider_a = Provider::with_id(
            "grok-a".to_string(),
            "Grok A".to_string(),
            grok_provider_config("https://a.example.com/v1", "a-key"),
            None,
        );
        let provider_b = Provider::with_id(
            "grok-b".to_string(),
            "Broken Grok".to_string(),
            json!({ "config": "not valid toml = [" }),
            None,
        );
        db.save_provider("grokbuild", &provider_a)
            .expect("save provider a");
        db.save_provider("grokbuild", &provider_b)
            .expect("save provider b");
        db.set_current_provider("grokbuild", "grok-a")
            .expect("set db current");
        crate::settings::set_current_provider(&AppType::GrokBuild, Some("grok-a"))
            .expect("set local current");

        let original_backup =
            serde_json::to_string(&provider_a.settings_config).expect("serialize backup");
        db.save_live_backup("grokbuild", &original_backup)
            .await
            .expect("seed backup");
        let takeover = crate::grok_config::apply_proxy_takeover(
            provider_a.settings_config["config"]
                .as_str()
                .expect("provider config"),
            "http://127.0.0.1:15721/grokbuild/v1",
            PROXY_TOKEN_PLACEHOLDER,
        )
        .expect("build takeover config");
        service
            .write_grok_live(&json!({ "config": takeover }))
            .expect("seed taken-over live");

        service
            .hot_switch_provider("grokbuild", "grok-b")
            .await
            .expect_err("invalid Grok config must fail");

        assert_eq!(
            crate::settings::get_effective_current_provider(&db, &AppType::GrokBuild)
                .expect("read current")
                .as_deref(),
            Some("grok-a")
        );
        assert_eq!(
            crate::settings::get_current_provider(&AppType::GrokBuild).as_deref(),
            Some("grok-a")
        );
        let backup = db
            .get_live_backup("grokbuild")
            .await
            .expect("read backup")
            .expect("backup exists");
        assert_eq!(backup.original_config, original_backup);
    }
}
