#![allow(non_snake_case)]

use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;

const UPDATER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
static SETTINGS_SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
// Both commands can hand off this process to a replacement.
static APP_RESTART_SCHEDULED: AtomicBool = AtomicBool::new(false);

struct AppRestartClaim<'a> {
    reservation: Option<&'a AtomicBool>,
}

impl<'a> AppRestartClaim<'a> {
    fn acquire(reservation: &'a AtomicBool) -> Option<Self> {
        reservation
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                reservation: Some(reservation),
            })
    }

    fn commit(mut self) {
        self.reservation = None;
    }
}

impl Drop for AppRestartClaim<'_> {
    fn drop(&mut self) {
        if let Some(reservation) = self.reservation {
            reservation.store(false, Ordering::Release);
        }
    }
}

/// Tauri Updater 使用自己的 HTTP client，不会自动继承代理转发器的 client。
/// 因此显式复用用户已保存的全局代理，避免模型能访问外网而更新器直连超时。
fn updater_builder_with_runtime_proxy(app: &AppHandle) -> tauri_plugin_updater::UpdaterBuilder {
    let builder = app.updater_builder().timeout(UPDATER_TIMEOUT);
    let Some(proxy_url) = crate::proxy::http_client::get_current_proxy_url() else {
        return builder;
    };

    match tauri::Url::parse(&proxy_url) {
        Ok(proxy) => builder.proxy(proxy),
        Err(_) => {
            log::warn!("应用更新器忽略了格式无效的全局代理地址");
            builder
        }
    }
}

/// 应用更新下载进度（通过 `update-download-progress` 事件发给前端）。
#[derive(Clone, serde::Serialize)]
struct UpdateDownloadProgress {
    downloaded: u64,
    total: Option<u64>,
}

/// Release metadata consumed by the shared frontend update context.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateInfo {
    pub current_version: String,
    pub available_version: String,
    pub notes: Option<String>,
    pub pub_date: Option<String>,
}

fn build_app_update_info(
    current_version: String,
    available_version: String,
    notes: Option<String>,
    pub_date: Option<String>,
) -> AppUpdateInfo {
    AppUpdateInfo {
        current_version,
        available_version,
        notes,
        pub_date,
    }
}

fn merge_settings_for_save(
    mut incoming: crate::settings::AppSettings,
    existing: &crate::settings::AppSettings,
) -> crate::settings::AppSettings {
    let incoming_webdav_present = incoming.webdav_sync.is_some();
    let incoming_s3_present = incoming.s3_sync.is_some();
    match (&mut incoming.webdav_sync, &existing.webdav_sync) {
        // incoming 没有 webdav → 保留现有
        (None, _) => {
            incoming.webdav_sync = existing.webdav_sync.clone();
        }
        // incoming 有 webdav 但密码为空，且现有有密码 → 填回现有密码
        // （get_settings_for_frontend 总是清空密码，所以通过 save_settings
        //   传入的空密码意味着"保持现有"而非"用户主动清空"）
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.password.is_empty() && !existing_sync.password.is_empty() =>
        {
            incoming_sync.password = existing_sync.password.clone();
        }
        _ => {}
    }
    match (&mut incoming.s3_sync, &existing.s3_sync) {
        // incoming 没有 s3 → 保留现有
        (None, _) => {
            incoming.s3_sync = existing.s3_sync.clone();
        }
        // incoming 有 s3 但密钥为空，且现有有密钥 → 填回现有密钥
        (Some(incoming_sync), Some(existing_sync))
            if incoming_sync.secret_access_key.is_empty()
                && !existing_sync.secret_access_key.is_empty() =>
        {
            incoming_sync.secret_access_key = existing_sync.secret_access_key.clone();
        }
        _ => {}
    }
    let merged_webdav = incoming.webdav_sync.clone();
    let merged_s3 = incoming.s3_sync.clone();
    crate::settings::preserve_dedicated_settings(&mut incoming, existing);
    // Preserve the historical merge contract for explicit cloud payloads.
    // Preset registry settings are device-local and owned by their dedicated
    // command, so full renderer saves must never replay a stale/redacted copy.
    if incoming_webdav_present {
        incoming.webdav_sync = merged_webdav;
    }
    if incoming_s3_present {
        incoming.s3_sync = merged_s3;
    }
    incoming
}

fn restore_codex_history_unify_settings(
    current: &mut crate::settings::AppSettings,
    previous: &crate::settings::AppSettings,
) {
    current.unify_codex_session_history = previous.unify_codex_session_history;
    current.unify_codex_migrate_existing = previous.unify_codex_migrate_existing;
    let previous_migration = previous
        .local_migrations
        .as_ref()
        .and_then(|migrations| migrations.codex_official_history_unify_v1.clone());
    if previous_migration.is_some() {
        current
            .local_migrations
            .get_or_insert_with(Default::default)
            .codex_official_history_unify_v1 = previous_migration;
    } else if let Some(migrations) = current.local_migrations.as_mut() {
        migrations.codex_official_history_unify_v1 = None;
    }
}

/// 获取设置
#[tauri::command]
pub async fn get_settings() -> Result<crate::settings::AppSettings, String> {
    super::run_command_blocking(|| Ok(crate::settings::get_settings_for_frontend())).await
}

#[tauri::command]
pub async fn get_tool_auto_update_settings(
) -> Result<std::collections::HashMap<String, bool>, String> {
    super::run_command_blocking(|| {
        let settings = crate::settings::get_settings();
        Ok(super::misc::VALID_TOOLS
            .iter()
            .map(|&tool| (tool.to_string(), settings.tool_auto_update_enabled(tool)))
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn set_tool_auto_update(
    tool: String,
    enabled: bool,
) -> Result<std::collections::HashMap<String, bool>, String> {
    if !super::misc::VALID_TOOLS.contains(&tool.as_str()) {
        return Err(format!("Unsupported tool: {tool}"));
    }
    super::run_command_blocking(move || {
        crate::settings::set_tool_auto_update(&tool, enabled).map_err(|error| error.to_string())?;
        let settings = crate::settings::get_settings();
        Ok(super::misc::VALID_TOOLS
            .iter()
            .map(|&tool| (tool.to_string(), settings.tool_auto_update_enabled(tool)))
            .collect())
    })
    .await
}

/// Run one opt-in CLI auto-update immediately after its policy is enabled.
///
/// Startup still performs the same check for policies that were already saved.
/// Keeping this as a separate command lets the settings write return promptly
/// while reusing the guarded updater instead of the broader manual update path.
#[tauri::command]
pub async fn run_tool_auto_update(app: AppHandle, tool: String) -> Result<bool, String> {
    let tool = super::misc::VALID_TOOLS
        .iter()
        .copied()
        .find(|candidate| *candidate == tool)
        .ok_or_else(|| format!("Unsupported tool: {tool}"))?;

    super::misc::auto_update_tool_if_needed(&app, tool).await
}

/// 保存设置
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSaveResult {
    pub settings_saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_injection: Option<crate::env_injection::EnvInjectionSyncReport>,
    pub opencode_config_changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_history_error: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SettingsSaveEffects {
    sync_env_injection: bool,
    start_watchdog: bool,
    refresh_tray: bool,
    opencode_config_changed: bool,
}

fn settings_save_effects(
    previous: &crate::settings::AppSettings,
    next: &crate::settings::AppSettings,
) -> SettingsSaveEffects {
    SettingsSaveEffects {
        sync_env_injection: previous.env_injection != next.env_injection
            || (next.env_injection.enabled
                && (previous.claude_config_dir != next.claude_config_dir
                    || previous.codex_config_dir != next.codex_config_dir)),
        start_watchdog: !previous.watchdog_enabled && next.watchdog_enabled,
        refresh_tray: previous.language != next.language
            || previous.visible_apps.clone().unwrap_or_default()
                != next.visible_apps.clone().unwrap_or_default(),
        opencode_config_changed: previous.opencode_config_dir != next.opencode_config_dir,
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(default)]
    pub first_run_notice_confirmed: Option<bool>,
    #[serde(default)]
    pub usage_confirmed: Option<bool>,
    #[serde(default)]
    pub common_config_confirmed: Option<bool>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub enable_stream_retry: Option<bool>,
    #[serde(default)]
    pub stream_retry_mode: Option<crate::settings::StreamRetryMode>,
    #[serde(default)]
    pub stream_retry_max_attempts: Option<u32>,
    #[serde(default)]
    pub stream_retry_unlimited_reconnects: Option<bool>,
    #[serde(default)]
    pub quota_collaboration: Option<QuotaCollaborationPatch>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaCollaborationPatch {
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub enforce_remaining_percent: Option<f64>,
}

fn apply_settings_patch(settings: &mut crate::settings::AppSettings, patch: SettingsPatch) {
    if let Some(value) = patch.first_run_notice_confirmed {
        settings.first_run_notice_confirmed = Some(value);
    }
    if let Some(value) = patch.usage_confirmed {
        settings.usage_confirmed = Some(value);
    }
    if let Some(value) = patch.common_config_confirmed {
        settings.common_config_confirmed = Some(value);
    }
    if let Some(value) = patch.language {
        settings.language = Some(value);
    }
    if let Some(value) = patch.enable_stream_retry {
        settings.enable_stream_retry = value;
    }
    if let Some(value) = patch.stream_retry_mode {
        settings.stream_retry_mode = value;
    }
    if let Some(value) = patch.stream_retry_max_attempts {
        settings.stream_retry_max_attempts = value.clamp(1, 3);
    }
    if let Some(value) = patch.stream_retry_unlimited_reconnects {
        settings.stream_retry_unlimited_reconnects = value;
    }
    if let Some(patch) = patch.quota_collaboration {
        if let Some(value) = patch.device_name {
            settings.quota_collaboration.device_name = value;
        }
        if let Some(value) = patch.mode {
            settings.quota_collaboration.mode = value;
        }
        if let Some(value) = patch.enforce_remaining_percent {
            settings.quota_collaboration.enforce_remaining_percent = value;
        }
    }
}

fn persist_settings_patch(patch: SettingsPatch) -> Result<bool, crate::error::AppError> {
    crate::settings::mutate_settings(|settings| {
        let language_changed = patch
            .language
            .as_ref()
            .is_some_and(|language| settings.language.as_ref() != Some(language));
        apply_settings_patch(settings, patch);
        language_changed
    })
}

/// Persist small UI changes without replaying a stale full settings snapshot.
#[tauri::command]
pub async fn patch_settings(app: AppHandle, patch: SettingsPatch) -> Result<(), String> {
    super::run_command_blocking(move || {
        let _save_guard = SETTINGS_SAVE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let language_changed = persist_settings_patch(patch).map_err(|error| error.to_string())?;
        if language_changed {
            crate::tray::refresh_tray_menu(&app);
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    settings: crate::settings::AppSettings,
) -> Result<SettingsSaveResult, String> {
    let app_for_save = app.clone();
    let (effects, env_injection, codex_history_error) = super::run_app_state_blocking(&app, move |state| {
        // Match each projection with the committed change, including rollback.
        let _save_guard = SETTINGS_SAVE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = crate::settings::get_settings();
        let merged = merge_settings_for_save(settings, &existing);
        let unify_codex_enabled = merged.unify_codex_session_history;
        let (effects, previous_history_settings) =
            crate::settings::update_settings_preserving_dedicated_settings(merged, |previous, next| {
                let previous_history_settings = (previous.unify_codex_session_history
                    != next.unify_codex_session_history)
                    .then(|| previous.clone());
                (settings_save_effects(previous, next), previous_history_settings)
            })
            .map_err(|error| error.to_string())?;
        let mut codex_history_error = None;

        // 统一会话开关变更时立即重写当前官方 Codex 供应商的 live 配置，
        // 不必等下一次切换才生效。
        if let Some(previous_history_settings) = previous_history_settings {
            // Roll back only the history switch if its live rewrite fails.
            if let Err(err) = crate::services::provider::reapply_current_codex_official_live(state) {
                log::warn!("统一 Codex 会话历史开关变更后重写 live 配置失败，回滚设置: {err}");
                if let Err(rollback_err) = crate::settings::mutate_settings(|current| {
                    restore_codex_history_unify_settings(current, &previous_history_settings);
                }) {
                    log::error!("回滚统一会话开关设置失败: {rollback_err}");
                }
                codex_history_error = Some(format!(
                    "统一 Codex 会话历史开关未生效（live 配置重写失败）: {err}"
                ));
            } else if unify_codex_enabled {
                // 后台执行存量迁移（openai 桶 → custom 桶；仅当用户勾选了迁入既有
                // 会话，函数内部自门控）。大会话目录可能要读数秒，不能阻塞设置保存；
                // 失败时不写完成标记，下次启动自动重试。
                tauri::async_runtime::spawn_blocking(|| {
                    match crate::codex_history_migration::maybe_migrate_codex_official_history_to_unified_bucket() {
                        Ok(outcome) => {
                            if let Some(reason) = outcome.skipped_reason {
                                log::debug!("○ Codex official history unify migration skipped: {reason}");
                            } else {
                                log::info!(
                                    "✓ Codex official history unify migration completed: jsonl_files={}, state_rows={}",
                                    outcome.migrated_jsonl_files,
                                    outcome.migrated_state_rows
                                );
                            }
                        }
                        Err(e) => {
                            log::warn!("✗ Codex official history unify migration failed: {e}");
                        }
                    }
                });
            } else {
                // 清除标记与迁移意愿，让重新开启并再次勾选时能补迁
                // 关闭期间落入 openai 桶的官方会话。
                if let Err(err) = crate::settings::clear_codex_official_history_unify_migration() {
                    log::warn!("清除统一会话迁移标记失败: {err}");
                }
                if let Err(err) = crate::settings::clear_codex_unify_migrate_existing() {
                    log::warn!("清除统一会话迁移意愿失败: {err}");
                }
            }
        }
        let env_injection = effects
            .sync_env_injection
            .then(crate::env_injection::sync_to_live_configs);
        if effects.refresh_tray {
            crate::tray::refresh_tray_menu(&app_for_save);
        }
        Ok((effects, env_injection, codex_history_error))
    })
    .await?;
    if effects.start_watchdog {
        let watchdog_port = app
            .state::<crate::store::AppState>()
            .db
            .get_proxy_config()
            .await
            .map(|config| config.listen_port)
            .unwrap_or(0);
        if let Err(error) = super::run_command_blocking(move || {
            crate::watchdog::ensure_supervisor(&crate::config::get_app_config_dir(), watchdog_port);
            Ok(())
        })
        .await
        {
            log::warn!("Failed to reconcile the saved watchdog setting: {error}");
        }
    }
    Ok(SettingsSaveResult {
        settings_saved: true,
        env_injection,
        opencode_config_changed: effects.opencode_config_changed,
        codex_history_error,
    })
}

/// Persist Request Health independently from the full settings form. This
/// avoids letting a stale renderer snapshot overwrite unrelated settings.
#[tauri::command]
pub async fn save_request_health_settings(
    config: crate::settings::RequestHealthConfig,
) -> Result<crate::settings::RequestHealthConfig, String> {
    super::run_command_blocking(move || {
        crate::settings::update_request_health_config(config).map_err(|e| e.to_string())
    })
    .await
}

/// Persist the master switch without publishing other Request Health drafts.
#[tauri::command]
pub async fn set_request_health_enabled(
    enabled: bool,
) -> Result<crate::settings::RequestHealthConfig, String> {
    super::run_command_blocking(move || {
        crate::settings::set_request_health_enabled(enabled).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn inspect_env_injection_status(
) -> Result<crate::env_injection::EnvInjectionSyncReport, String> {
    super::run_command_blocking(|| {
        let settings = crate::settings::get_settings();
        Ok(crate::env_injection::inspect_status(
            &settings.env_injection,
        ))
    })
    .await
}

#[tauri::command]
pub async fn retry_env_injection_sync(
) -> Result<crate::env_injection::EnvInjectionSyncReport, String> {
    super::run_command_blocking(|| Ok(crate::env_injection::sync_to_live_configs())).await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexUnifyHistoryRestoreResult {
    pub restored_jsonl_files: usize,
    pub restored_state_rows: usize,
    /// 还原被跳过的原因（如当前目录没有账本），前端据此提示而非报"成功 0 项"。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
}

/// 是否存在统一会话开关的迁移备份（决定关闭弹窗里是否显示"恢复备份"勾选）。
#[tauri::command]
pub async fn has_codex_unify_history_backup() -> Result<bool, String> {
    super::run_command_blocking(|| {
        Ok(crate::codex_history_migration::has_codex_official_history_unify_backup())
    })
    .await
}

/// 按迁移备份账本把当时迁入共享桶的官方会话还原回 "openai" 桶。
/// 由关闭统一会话开关的确认弹窗触发；幂等，可安全重试。
#[tauri::command]
pub async fn restore_codex_unified_history() -> Result<CodexUnifyHistoryRestoreResult, String> {
    let outcome = tauri::async_runtime::spawn_blocking(|| {
        crate::codex_history_migration::restore_codex_official_history_from_backups()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Some(reason) = &outcome.skipped_reason {
        log::debug!("○ Codex official history restore skipped: {reason}");
    } else {
        log::info!(
            "✓ Codex official history restored from backups: jsonl_files={}, state_rows={}",
            outcome.restored_jsonl_files,
            outcome.restored_state_rows
        );
    }

    Ok(CodexUnifyHistoryRestoreResult {
        restored_jsonl_files: outcome.restored_jsonl_files,
        restored_state_rows: outcome.restored_state_rows,
        skipped_reason: outcome.skipped_reason,
    })
}

/// 重启应用程序（当 app_config_dir 变更后使用）
#[tauri::command]
pub async fn restart_app(app: AppHandle) -> Result<bool, String> {
    let Some(claim) = AppRestartClaim::acquire(&APP_RESTART_SCHEDULED) else {
        log::debug!("应用重启已排队，忽略重复重启请求");
        return Ok(false);
    };
    crate::save_window_state_before_exit(&app);

    // 在后台延迟重启，让函数有时间返回响应
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        // app.restart() 走 RESTART_EXIT_CODE 路径，ExitRequested 处理器会直接
        // 放行给 Tauri 默认 re-exec，不执行代理/Live 清理。但本命令用于
        // app_config_dir 变更后的重启：新实例会切到新数据库，拿不到旧库里的
        // Live 备份，无法恢复被接管的 Live 配置。因此必须趁旧实例的事件循环
        // 仍存活，在这里同步完成恢复（保留代理状态，新实例启动时自动重新接管）。
        crate::cleanup_before_exit(&app).await;
        claim.commit();
        app.restart();
    });
    Ok(true)
}

/// 下载并安装应用更新，然后由后端直接重启应用。
///
/// macOS 更新会原地替换 `.app` bundle。如果先返回前端、再让旧 WebView 调
/// `process.relaunch()`，旧进程可能已经处在 bundle 被替换后的不稳定窗口期。
/// 这里把退出清理、安装和重启串在同一个后端流程中，避免依赖旧前端继续执行。
#[tauri::command]
pub async fn install_update_and_restart(app: AppHandle) -> Result<bool, String> {
    let Some(claim) = AppRestartClaim::acquire(&APP_RESTART_SCHEDULED) else {
        log::debug!("应用更新或重启已在进行中，合并重复更新请求");
        // The active command owns the operation and reports any error to its
        // caller. A false result would display "up to date" for this request.
        return Ok(true);
    };
    let updater = updater_builder_with_runtime_proxy(&app)
        .build()
        .map_err(|e| format!("初始化更新器失败: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("检查更新失败: {e}"))?
    else {
        return Ok(false);
    };

    log::info!("开始下载应用更新: {}", update.version);
    let progress_handle = app.clone();
    let mut downloaded: u64 = 0;
    let bytes = update
        .download(
            move |chunk_len, content_len| {
                downloaded = downloaded.saturating_add(chunk_len as u64);
                let _ = progress_handle.emit(
                    "update-download-progress",
                    UpdateDownloadProgress {
                        downloaded,
                        total: content_len,
                    },
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("下载更新失败: {e}"))?;

    log::info!("开始安装应用更新: {}", update.version);

    #[cfg(target_os = "windows")]
    {
        // Windows updater 会在 install() 内启动安装器并直接退出当前进程
        // （插件内部 std::process::exit(0)，绕过 TrayIcon::drop、不发
        // NIM_DELETE，会残留死图标——与托盘"退出"路径相同的问题）。
        // 因此清理只能放在 install 前执行，且必须显式移除托盘图标。
        crate::save_window_state_before_exit(&app);
        crate::cleanup_before_exit(&app).await;
        crate::app_exit_monitor::record_clean_exit("windows_update_install", 0);
        crate::remove_tray_icon_before_exit(&app);
        crate::destroy_single_instance_lock(&app);
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        update.install(bytes).map_err(|e| {
            format!(
                "Windows 更新安装失败: {e}。已执行退出前清理，代理或 Live 接管可能已暂停；请重启应用或重新开启代理后再试。"
            )
        })?;
        claim.commit();
        Ok(true)
    }

    #[cfg(not(target_os = "windows"))]
    {
        // macOS/Linux install() 会返回；先安装，避免安装失败时误停代理/撤回接管。
        update
            .install(bytes)
            .map_err(|e| format!("安装更新失败: {e}"))?;
        claim.commit();

        crate::save_window_state_before_exit(&app);
        crate::cleanup_before_exit(&app).await;

        log::info!("应用更新安装完成，正在重启应用");
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        crate::restart_process(&app);
    }
}

/// 检查是否有可用的应用更新，返回可用的新版本号（无更新时返回 None）。
///
/// 数据库版本过新的恢复界面用它判断：升级应用能否解决问题。若返回 None，说明
/// 已是最新版本，但数据库仍不兼容（通常由第三方客户端或更高版本创建），应提示用户
/// 升级无法解决，而不是让其反复尝试。
#[tauri::command]
pub async fn check_app_update_available(app: AppHandle) -> Result<Option<String>, String> {
    let updater = updater_builder_with_runtime_proxy(&app)
        .build()
        .map_err(|e| format!("初始化更新器失败: {e}"))?;
    let update = updater
        .check()
        .await
        .map_err(|e| format!("检查更新失败: {e}"))?;
    Ok(update.map(|u| u.version))
}

/// Check for an application update through the same proxy-aware updater used
/// for download and installation, and return the metadata needed by the UI.
#[tauri::command]
pub async fn check_app_update(app: AppHandle) -> Result<Option<AppUpdateInfo>, String> {
    let updater = updater_builder_with_runtime_proxy(&app)
        .build()
        .map_err(|e| format!("初始化更新器失败: {e}"))?;
    let update = updater
        .check()
        .await
        .map_err(|e| format!("检查更新失败: {e}"))?;

    Ok(update.map(|update| {
        build_app_update_info(
            update.current_version,
            update.version,
            update.body,
            update.date.map(|date| date.to_string()),
        )
    }))
}

/// 获取 app_config_dir 覆盖配置 (从 Store)
#[tauri::command]
pub async fn get_app_config_dir_override(app: AppHandle) -> Result<Option<String>, String> {
    super::run_command_blocking(move || {
        Ok(crate::app_store::refresh_app_config_dir_override(&app)
            .map(|p| p.to_string_lossy().to_string()))
    })
    .await
}

/// 设置 app_config_dir 覆盖配置 (到 Store)
#[tauri::command]
pub async fn set_app_config_dir_override(
    app: AppHandle,
    path: Option<String>,
) -> Result<bool, String> {
    super::run_command_blocking(move || {
        crate::app_store::set_app_config_dir_to_store(&app, path.as_deref())?;
        Ok(true)
    })
    .await
}

/// 设置开机自启
#[tauri::command]
pub async fn set_auto_launch(enabled: bool) -> Result<bool, String> {
    super::run_command_blocking(move || {
        if enabled {
            crate::auto_launch::enable_auto_launch()
                .map_err(|e| format!("启用开机自启失败: {e}"))?;
        } else {
            crate::auto_launch::disable_auto_launch()
                .map_err(|e| format!("禁用开机自启失败: {e}"))?;
        }
        Ok(true)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        apply_settings_patch, build_app_update_info, merge_settings_for_save,
        restore_codex_history_unify_settings, settings_save_effects, AppRestartClaim,
        SettingsPatch, SettingsSaveEffects,
    };
    use crate::settings::{CodexEgressTimezoneMode, CodexEgressTimezoneSettings};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn restart_claim_excludes_overlapping_operations_until_released_or_committed() {
        let reservation = AtomicBool::new(false);
        let update = AppRestartClaim::acquire(&reservation).expect("first update owns restart");
        assert!(AppRestartClaim::acquire(&reservation).is_none());
        assert!(AppRestartClaim::acquire(&reservation).is_none());
        drop(update);

        let restart = AppRestartClaim::acquire(&reservation).expect("failed update released claim");
        restart.commit();
        assert!(AppRestartClaim::acquire(&reservation).is_none());
    }

    #[test]
    fn window_preference_does_not_schedule_runtime_reconciliation() {
        let previous = AppSettings {
            watchdog_enabled: true,
            ..AppSettings::default()
        };
        let mut next = previous.clone();
        next.env_injection.enabled = true;
        let previous = next.clone();
        next.minimize_to_tray_on_close = !previous.minimize_to_tray_on_close;
        next.visible_apps = Some(crate::settings::VisibleApps::default());

        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects::default()
        );
    }

    #[test]
    fn settings_changes_schedule_only_the_affected_runtime_work() {
        let previous = AppSettings {
            watchdog_enabled: false,
            ..AppSettings::default()
        };
        let mut next = previous.clone();
        next.watchdog_enabled = true;
        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects {
                start_watchdog: true,
                ..SettingsSaveEffects::default()
            }
        );
        assert_eq!(
            settings_save_effects(&next, &previous),
            SettingsSaveEffects::default()
        );

        let mut next = previous.clone();
        next.env_injection.enabled = true;
        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects {
                sync_env_injection: true,
                ..SettingsSaveEffects::default()
            }
        );
        let enabled = next.clone();
        next.codex_config_dir = Some("new-codex-dir".to_string());
        assert_eq!(
            settings_save_effects(&enabled, &next),
            SettingsSaveEffects {
                sync_env_injection: true,
                ..SettingsSaveEffects::default()
            }
        );

        let mut next = previous.clone();
        next.language = Some("ja".to_string());
        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects {
                refresh_tray: true,
                ..SettingsSaveEffects::default()
            }
        );
        let mut next = previous.clone();
        next.visible_apps = Some(crate::settings::VisibleApps {
            codex: false,
            ..crate::settings::VisibleApps::default()
        });
        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects {
                refresh_tray: true,
                ..SettingsSaveEffects::default()
            }
        );

        let mut next = previous.clone();
        next.opencode_config_dir = Some("new-opencode-dir".to_string());
        assert_eq!(
            settings_save_effects(&previous, &next),
            SettingsSaveEffects {
                opencode_config_changed: true,
                ..SettingsSaveEffects::default()
            }
        );
    }

    #[test]
    fn stale_frontend_save_preserves_tool_auto_update_preferences() {
        let mut existing = crate::settings::AppSettings::default();
        existing.tool_auto_update.insert("gemini".to_string(), true);
        existing.auto_update_codex_cli = true;
        let mut incoming = crate::settings::AppSettings::default();
        incoming.tool_auto_update.insert("codex".to_string(), false);
        incoming.language = Some("ja".to_string());
        let merged = merge_settings_for_save(incoming, &existing);
        assert_eq!(merged.tool_auto_update, existing.tool_auto_update);
        assert!(merged.auto_update_codex_cli);
        assert_eq!(merged.language.as_deref(), Some("ja"));
    }

    #[test]
    fn stale_general_save_preserves_dedicated_request_health_configuration() {
        let mut existing = AppSettings::default();
        existing.request_health.enabled = true;
        existing.request_health.large_request_threshold_bytes = 512 * 1024;
        existing
            .request_health
            .windows_notifications_snoozed_until_ms = Some(9_999_999_999_999);
        let mut stale_form = AppSettings::default();
        stale_form.language = Some("ja".to_string());

        let merged = merge_settings_for_save(stale_form, &existing);

        assert_eq!(merged.request_health, existing.request_health);
        assert_eq!(merged.language.as_deref(), Some("ja"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn stream_retry_policy_survives_reload_and_stale_general_saves() {
        use crate::settings::StreamRetryMode;

        let home = crate::config::TestHomeGuard::new();
        let initial = AppSettings {
            language: Some("en".to_string()),
            ..AppSettings::default()
        };
        crate::settings::update_settings(initial.clone()).expect("persist initial settings");

        super::persist_settings_patch(
            serde_json::from_value(serde_json::json!({
                "enableStreamRetry": true,
                "streamRetryMode": "aggressive",
                "streamRetryMaxAttempts": 2,
                "streamRetryUnlimitedReconnects": true,
            }))
            .expect("decode the retry control patch"),
        )
        .expect("enable continuation through the dedicated retry control");
        crate::settings::reload_settings().expect("reload retry policy");
        assert_eq!(crate::settings::get_settings().stream_recovery_budget(), 2);

        let mut stale_form = initial;
        stale_form.language = Some("ja".to_string());
        crate::settings::update_settings_preserving_dedicated_settings(
            stale_form.clone(),
            |_, _| (),
        )
        .expect("save unrelated General setting from a stale form");
        crate::settings::reload_settings().expect("reload after unrelated General save");

        let persisted: AppSettings = serde_json::from_slice(
            &std::fs::read(home.path().join(".cc-switch/settings.json"))
                .expect("read durable settings"),
        )
        .expect("parse durable settings");
        assert_eq!(persisted.stream_retry_mode, StreamRetryMode::Aggressive);
        assert!(persisted.enable_stream_retry);
        assert_eq!(persisted.stream_retry_max_attempts, 2);
        assert!(persisted.stream_retry_unlimited_reconnects_effective());
        assert_eq!(persisted.stream_recovery_budget(), 2);
        assert_eq!(persisted.language.as_deref(), Some("ja"));

        // Deliberate retry policy changes still belong to the patch command.
        // A stale full form cannot re-enable recovery after it has been stopped.
        for (mode, enabled, budget) in [
            (StreamRetryMode::Off, false, 0),
            (StreamRetryMode::Safe, true, 0),
            (StreamRetryMode::Aggressive, true, 3),
        ] {
            super::persist_settings_patch(SettingsPatch {
                enable_stream_retry: Some(enabled),
                stream_retry_mode: Some(mode),
                stream_retry_max_attempts: Some(3),
                ..SettingsPatch::default()
            })
            .expect("persist intentional retry policy change");
            crate::settings::update_settings_preserving_dedicated_settings(
                stale_form.clone(),
                |_, _| (),
            )
            .expect("save unrelated stale form after retry policy change");
            crate::settings::reload_settings().expect("reload intentional retry policy");
            let current = crate::settings::get_settings();
            assert_eq!(current.stream_retry_mode, mode);
            assert_eq!(current.enable_stream_retry, enabled);
            assert_eq!(current.stream_retry_max_attempts, 3);
            assert_eq!(current.stream_recovery_budget(), budget);
            assert!(current.stream_retry_unlimited_reconnects);
            assert_eq!(
                current.stream_retry_unlimited_reconnects_effective(),
                mode == StreamRetryMode::Aggressive
            );
        }

        let stale_opted_in_form = crate::settings::get_settings();
        super::persist_settings_patch(SettingsPatch {
            stream_retry_unlimited_reconnects: Some(false),
            ..SettingsPatch::default()
        })
        .expect("turn off unlimited reconnects through the retry control");
        crate::settings::update_settings_preserving_dedicated_settings(
            stale_opted_in_form,
            |_, _| (),
        )
        .expect("save unrelated stale form after disabling unlimited reconnects");
        crate::settings::reload_settings().expect("reload after disabling unlimited reconnects");
        let current = crate::settings::get_settings();
        assert!(!current.stream_retry_unlimited_reconnects);
        assert!(!current.stream_retry_unlimited_reconnects_effective());
        assert_eq!(current.stream_recovery_budget(), 3);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn request_health_master_switch_survives_reload_and_stale_general_saves() {
        use crate::settings::{
            RequestHealthConfig, RequestHealthReviewMode, RequestOptimizationMode,
        };

        let home = crate::config::TestHomeGuard::new();
        let initial = AppSettings {
            language: Some("en".to_string()),
            request_health: RequestHealthConfig {
                enabled: true,
                optimization_mode: RequestOptimizationMode::Diagnose,
                large_request_threshold_bytes: 512 * 1024,
                max_codex_input_tokens: 150_000,
                review_timeout_seconds: 120,
                review_mode: RequestHealthReviewMode::SustainedGrowth,
                summarize_and_restart_enabled: false,
                windows_notifications_enabled: false,
                windows_notification_snooze_hours: 7,
                windows_notifications_snoozed_until_ms: Some(9_999_999_999_999),
            },
            ..AppSettings::default()
        };
        crate::settings::update_settings(initial.clone()).expect("persist initial settings");
        let mut expected = initial.request_health.clone();
        expected.enabled = false;

        let disabled = super::set_request_health_enabled(false)
            .await
            .expect("persist master switch without a full form save");

        assert_eq!(disabled, expected);
        crate::settings::reload_settings().expect("reload settings after a restart");
        assert_eq!(crate::settings::get_settings().request_health, expected);
        crate::settings::set_tool_auto_update("codex", true).expect("save unrelated preference");
        let mut stale_form = initial.clone();
        stale_form.language = Some("ja".to_string());
        crate::settings::update_settings_preserving_dedicated_settings(stale_form, |_, _| ())
            .expect("persist stale General form");
        crate::settings::reload_settings().expect("reload after unrelated saves");

        let persisted: AppSettings = serde_json::from_slice(
            &std::fs::read(home.path().join(".cc-switch/settings.json"))
                .expect("read durable settings"),
        )
        .expect("parse durable settings");
        assert_eq!(persisted.request_health, expected);
        assert_eq!(persisted.language.as_deref(), Some("ja"));
        assert!(persisted.tool_auto_update_enabled("codex"));

        let mut edited = expected.clone();
        edited.large_request_threshold_bytes = 768 * 1024;
        edited.windows_notifications_snoozed_until_ms = None;
        let saved = super::save_request_health_settings(edited)
            .await
            .expect("save other Request Health options while disabled");
        expected.large_request_threshold_bytes = 768 * 1024;
        assert_eq!(saved, expected);
        crate::settings::reload_settings().expect("reload full Request Health save");
        assert_eq!(crate::settings::get_settings().request_health, expected);

        expected.enabled = true;
        assert_eq!(
            super::set_request_health_enabled(true)
                .await
                .expect("re-enable without replacing options"),
            expected
        );
        crate::settings::reload_settings().expect("reload re-enabled Request Health");
        assert_eq!(crate::settings::get_settings().request_health, expected);
        assert_eq!(
            crate::settings::get_settings().language.as_deref(),
            Some("ja")
        );
    }

    #[test]
    fn save_settings_keeps_the_watchdog_toggle_value_from_the_incoming_form() {
        let existing = AppSettings {
            watchdog_enabled: true,
            ..AppSettings::default()
        };
        let incoming = AppSettings {
            watchdog_enabled: false,
            ..AppSettings::default()
        };

        assert!(!merge_settings_for_save(incoming, &existing).watchdog_enabled);
    }

    #[tokio::test]
    async fn tool_auto_update_rejects_unsupported_targets() {
        assert!(super::set_tool_auto_update("npm".to_string(), true)
            .await
            .is_err());
    }

    #[test]
    fn stale_frontend_save_preserves_newer_automatic_egress_detection() {
        let mut existing = crate::settings::AppSettings::default();
        existing.codex_egress_timezone = CodexEgressTimezoneSettings {
            mode: CodexEgressTimezoneMode::Auto,
            detected_timezone: Some("America/Los_Angeles".to_string()),
            detected_at: Some(2_000),
            detected_egress_ip: Some("8.8.8.\u{2026}".to_string()),
            last_probe_trigger: Some("proxy_failure".to_string()),
            last_applied_timezone: Some("Asia/Taipei".to_string()),
            last_applied_at: Some(1_900),
            ..CodexEgressTimezoneSettings::default()
        };
        let mut incoming = existing.clone();
        incoming.codex_egress_timezone.detected_timezone = Some("Asia/Taipei".to_string());
        incoming.codex_egress_timezone.detected_at = Some(1_000);
        incoming.codex_egress_timezone.detected_egress_ip = Some("203.0.113.\u{2026}".to_string());
        incoming.codex_egress_timezone.monitor_interval_minutes = 30;
        incoming.codex_egress_timezone.last_applied_timezone = None;
        incoming.codex_egress_timezone.last_applied_at = None;

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.codex_egress_timezone.detected_timezone.as_deref(),
            Some("America/Los_Angeles")
        );
        assert_eq!(merged.codex_egress_timezone.detected_at, Some(2_000));
        assert_eq!(merged.codex_egress_timezone.monitor_interval_minutes, 30);
        assert_eq!(
            merged
                .codex_egress_timezone
                .last_applied_timezone
                .as_deref(),
            Some("Asia/Taipei")
        );
        assert_eq!(merged.codex_egress_timezone.last_applied_at, Some(1_900));
    }

    #[test]
    fn settings_patch_changes_only_requested_fields_and_clamps_retry_values() {
        let mut settings = crate::settings::AppSettings {
            language: Some("zh".to_string()),
            first_run_notice_confirmed: Some(false),
            stream_retry_max_attempts: 3,
            ..crate::settings::AppSettings::default()
        };
        let patch = SettingsPatch {
            language: Some("en".to_string()),
            first_run_notice_confirmed: Some(true),
            stream_retry_max_attempts: Some(99),
            ..SettingsPatch::default()
        };

        apply_settings_patch(&mut settings, patch);

        assert_eq!(settings.language.as_deref(), Some("en"));
        assert_eq!(settings.first_run_notice_confirmed, Some(true));
        assert_eq!(settings.stream_retry_max_attempts, 3);
        assert_eq!(settings.common_config_confirmed, None);
        assert_eq!(settings.quota_collaboration.mode, "observe");
    }

    #[test]
    fn history_reapply_rollback_preserves_concurrent_user_settings() {
        let mut previous = AppSettings::default();
        previous.unify_codex_session_history = true;
        previous.unify_codex_migrate_existing = Some(true);
        let mut current = previous.clone();
        current.unify_codex_session_history = false;
        current.unify_codex_migrate_existing = None;
        current.language = Some("ja".to_string());
        current.request_health.enabled = true;

        restore_codex_history_unify_settings(&mut current, &previous);

        assert!(current.unify_codex_session_history);
        assert_eq!(current.unify_codex_migrate_existing, Some(true));
        assert_eq!(current.language.as_deref(), Some("ja"));
        assert!(current.request_health.enabled);
    }
    use crate::services::preset_registry::PresetRegistrySettings;
    use crate::settings::{
        AppSettings, CodexOfficialHistoryUnifyMigration, CodexProviderTemplateMigration,
        CodexThirdPartyHistoryProviderBucketMigration, LocalMigrations, S3SyncSettings,
        WebDavSyncSettings,
    };

    #[test]
    fn check_app_update_info_preserves_release_metadata() {
        let info = build_app_update_info(
            "3.19.1-19".to_string(),
            "3.19.1-20".to_string(),
            Some("Fix updater routing".to_string()),
            Some("2026-08-11T08:00:00Z".to_string()),
        );

        assert_eq!(info.current_version, "3.19.1-19");
        assert_eq!(info.available_version, "3.19.1-20");
        assert_eq!(info.notes.as_deref(), Some("Fix updater routing"));
        assert_eq!(info.pub_date.as_deref(), Some("2026-08-11T08:00:00Z"));

        let json = serde_json::to_value(info).expect("serialize app update info");
        assert_eq!(json["currentVersion"], "3.19.1-19");
        assert_eq!(json["availableVersion"], "3.19.1-20");
        assert_eq!(json["notes"], "Fix updater routing");
        assert_eq!(json["pubDate"], "2026-08-11T08:00:00Z");
    }

    #[test]
    fn save_settings_should_preserve_existing_webdav_when_payload_omits_it() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "secret".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.webdav_sync.is_some());
        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.base_url.as_str()),
            Some("https://dav.example.com")
        );
    }

    #[test]
    fn save_settings_should_keep_incoming_webdav_when_present() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.old.example.com".to_string(),
                username: "old".to_string(),
                password: "old-pass".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.new.example.com".to_string(),
                username: "new".to_string(),
                password: "new-pass".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.base_url.as_str()),
            Some("https://dav.new.example.com")
        );
    }

    /// Regression test: frontend always receives empty password from
    /// get_settings_for_frontend(). If a component accidentally spreads
    /// the full settings object into save_settings, the empty password
    /// must NOT overwrite the existing one.
    #[test]
    fn save_settings_should_preserve_password_when_incoming_has_empty_password() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "secret".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        // Simulate frontend sending settings with cleared password
        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.password.as_str()),
            Some("secret"),
            "empty password from frontend must not overwrite existing password"
        );
    }

    /// When both incoming and existing have no password, merge should
    /// work without panicking and keep the empty state.
    #[test]
    fn save_settings_should_handle_both_empty_passwords() {
        let existing = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                base_url: "https://dav.example.com".to_string(),
                username: "alice".to_string(),
                password: "".to_string(),
                ..WebDavSyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged.webdav_sync.as_ref().map(|v| v.password.as_str()),
            Some("")
        );
    }

    #[test]
    fn save_settings_should_preserve_existing_s3_when_payload_omits_it() {
        let existing = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "secret".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.s3_sync.is_some());
        assert_eq!(
            merged
                .s3_sync
                .as_ref()
                .map(|v| v.secret_access_key.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn save_settings_should_preserve_s3_secret_when_incoming_has_empty_secret() {
        let existing = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "secret".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            s3_sync: Some(S3SyncSettings {
                bucket: "bucket".to_string(),
                access_key_id: "ak".to_string(),
                secret_access_key: "".to_string(),
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        };

        let merged = merge_settings_for_save(incoming, &existing);

        assert_eq!(
            merged
                .s3_sync
                .as_ref()
                .map(|v| v.secret_access_key.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn save_settings_should_ignore_redacted_incoming_preset_registry() {
        let existing = AppSettings {
            preset_registry: Some(PresetRegistrySettings {
                schema_version: 1,
                sources: vec![crate::services::preset_registry::PresetSource {
                    id: "team".to_string(),
                    kind: crate::services::preset_registry::PresetSourceKind::WebDav,
                    trust: crate::services::preset_registry::PresetTrust::Local,
                    enabled: true,
                    base_url: "https://presets.example.test".to_string(),
                    username: "fixture-user".to_string(),
                    password: "fixture-password-not-real".to_string(),
                    remote_root: "presets".to_string(),
                    profile: "default".to_string(),
                    public_key: String::new(),
                    last_checked_at: 1_900,
                    last_accepted_version: "2026.10.15".to_string(),
                }],
            }),
            ..AppSettings::default()
        };
        let mut incoming = existing.clone();
        let source = incoming
            .preset_registry
            .as_mut()
            .and_then(|registry| registry.sources.first_mut())
            .expect("incoming registry source");
        source.base_url = "https://stale.example.test".to_string();
        source.password.clear();
        source.last_accepted_version = "stale".to_string();

        let merged = merge_settings_for_save(incoming, &existing);
        let source = merged
            .preset_registry
            .as_ref()
            .and_then(|registry| registry.sources.first())
            .expect("merged registry source");

        assert_eq!(source.base_url, "https://presets.example.test");
        assert_eq!(source.password, "fixture-password-not-real");
        assert_eq!(source.last_accepted_version, "2026.10.15");
    }

    #[test]
    fn save_settings_should_preserve_local_migrations_when_payload_omits_it() {
        let existing = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_third_party_history_provider_bucket_v1: Some(
                    CodexThirdPartyHistoryProviderBucketMigration {
                        completed_at: "2026-05-20T00:00:00Z".to_string(),
                        target_provider_id: "custom".to_string(),
                        source_provider_ids: vec!["rightcode".to_string()],
                        migrated_jsonl_files: 2,
                        migrated_state_rows: 3,
                        scanned_history_files: true,
                    },
                ),
                codex_openai_history_provider_bucket_v2: Some(
                    CodexThirdPartyHistoryProviderBucketMigration {
                        completed_at: "2026-05-20T00:00:30Z".to_string(),
                        target_provider_id: "openai".to_string(),
                        source_provider_ids: vec!["custom".to_string()],
                        migrated_jsonl_files: 5,
                        migrated_state_rows: 8,
                        scanned_history_files: true,
                    },
                ),
                codex_provider_template_v1: Some(CodexProviderTemplateMigration {
                    completed_at: "2026-05-20T00:01:00Z".to_string(),
                    migrated_provider_ids: vec!["legacy".to_string()],
                }),
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 5,
                    migrated_state_rows: 7,
                    codex_config_dir: None,
                }),
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings::default();
        let merged = merge_settings_for_save(incoming, &existing);

        let migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| {
                migrations
                    .codex_third_party_history_provider_bucket_v1
                    .as_ref()
            })
            .expect("local migration marker should be preserved");
        assert_eq!(migration.target_provider_id, "custom");
        assert_eq!(migration.migrated_jsonl_files, 2);
        assert_eq!(migration.migrated_state_rows, 3);
        let openai_migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_openai_history_provider_bucket_v2.as_ref())
            .expect("OpenAI history migration marker should be preserved");
        assert_eq!(openai_migration.target_provider_id, "openai");
        assert_eq!(openai_migration.migrated_jsonl_files, 5);
        assert_eq!(openai_migration.migrated_state_rows, 8);

        let template_migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_provider_template_v1.as_ref())
            .expect("template migration marker should be preserved");
        assert_eq!(
            template_migration.migrated_provider_ids,
            vec!["legacy".to_string()]
        );

        let unify_migration = merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_official_history_unify_v1.as_ref())
            .expect("official unify migration marker should be preserved");
        assert_eq!(unify_migration.migrated_jsonl_files, 5);
        assert_eq!(unify_migration.migrated_state_rows, 7);
    }

    /// incoming 带有 local_migrations（哪怕是空的）也不能覆盖后端维护的标记。
    #[test]
    fn save_settings_should_keep_backend_migration_markers_over_incoming() {
        let existing = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_third_party_history_provider_bucket_v1: None,
                codex_openai_history_provider_bucket_v2: None,
                codex_provider_template_v1: None,
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 1,
                    migrated_state_rows: 2,
                    codex_config_dir: None,
                }),
            }),
            ..AppSettings::default()
        };

        let incoming = AppSettings {
            local_migrations: Some(LocalMigrations::default()),
            ..AppSettings::default()
        };
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged
            .local_migrations
            .as_ref()
            .and_then(|migrations| migrations.codex_official_history_unify_v1.as_ref())
            .is_some());
    }

    /// 后端清掉 marker 后（如关闭统一会话开关）、前端缓存刷新前的全量保存
    /// 会携带旧 marker；merge 必须忽略它，否则被"复活"的标记会让重新开启
    /// 时误判已迁移而漏迁。
    #[test]
    fn save_settings_should_ignore_stale_incoming_migration_markers() {
        let existing = AppSettings::default();

        let incoming = AppSettings {
            local_migrations: Some(LocalMigrations {
                codex_official_history_unify_v1: Some(CodexOfficialHistoryUnifyMigration {
                    completed_at: "2026-06-12T00:00:00Z".to_string(),
                    target_provider_id: "custom".to_string(),
                    migrated_jsonl_files: 1,
                    migrated_state_rows: 2,
                    codex_config_dir: None,
                }),
                ..LocalMigrations::default()
            }),
            ..AppSettings::default()
        };
        let merged = merge_settings_for_save(incoming, &existing);

        assert!(merged.local_migrations.is_none());
    }
}

/// 获取开机自启状态
#[tauri::command]
pub async fn get_auto_launch_status() -> Result<bool, String> {
    super::run_command_blocking(|| {
        crate::auto_launch::is_auto_launch_enabled()
            .map_err(|e| format!("获取开机自启状态失败: {e}"))
    })
    .await
}

/// 获取整流器配置
#[tauri::command]
pub async fn get_rectifier_config(
    app: AppHandle,
) -> Result<crate::proxy::types::RectifierConfig, String> {
    super::run_app_state_blocking(&app, |state| {
        state.db.get_rectifier_config().map_err(|e| e.to_string())
    })
    .await
}

/// 设置整流器配置
#[tauri::command]
pub async fn set_rectifier_config(
    app: AppHandle,
    config: crate::proxy::types::RectifierConfig,
) -> Result<bool, String> {
    super::run_app_state_blocking(&app, move |state| {
        state
            .db
            .set_rectifier_config(&config)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
}

/// 获取优化器配置
#[tauri::command]
pub async fn get_optimizer_config(
    app: AppHandle,
) -> Result<crate::proxy::types::OptimizerConfig, String> {
    super::run_app_state_blocking(&app, |state| {
        state.db.get_optimizer_config().map_err(|e| e.to_string())
    })
    .await
}

/// 设置优化器配置
#[tauri::command]
pub async fn set_optimizer_config(
    app: AppHandle,
    config: crate::proxy::types::OptimizerConfig,
) -> Result<bool, String> {
    super::run_app_state_blocking(&app, move |state| {
        state
            .db
            .set_optimizer_config(&config)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
}

/// 获取 Copilot 优化器配置
#[tauri::command]
pub async fn get_copilot_optimizer_config(
    app: AppHandle,
) -> Result<crate::proxy::types::CopilotOptimizerConfig, String> {
    super::run_app_state_blocking(&app, |state| {
        state
            .db
            .get_copilot_optimizer_config()
            .map_err(|e| e.to_string())
    })
    .await
}

/// 设置 Copilot 优化器配置
#[tauri::command]
pub async fn set_copilot_optimizer_config(
    app: AppHandle,
    config: crate::proxy::types::CopilotOptimizerConfig,
) -> Result<bool, String> {
    super::run_app_state_blocking(&app, move |state| {
        state
            .db
            .set_copilot_optimizer_config(&config)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
}

/// 获取日志配置
#[tauri::command]
pub async fn get_log_config(app: AppHandle) -> Result<crate::proxy::types::LogConfig, String> {
    super::run_app_state_blocking(&app, |state| {
        state.db.get_log_config().map_err(|e| e.to_string())
    })
    .await
}

/// 设置日志配置
#[tauri::command]
pub async fn set_log_config(
    app: AppHandle,
    config: crate::proxy::types::LogConfig,
) -> Result<bool, String> {
    super::run_app_state_blocking(&app, move |state| {
        state
            .db
            .set_log_config(&config)
            .map_err(|e| e.to_string())?;
        log::set_max_level(config.to_level_filter());
        log::info!(
            "日志配置已更新: enabled={}, level={}",
            config.enabled,
            config.level
        );
        Ok(true)
    })
    .await
}

/// 打开应用日志目录。
///
/// 目录中包含 `cc-switch.log`、`app-exit-events.jsonl`、`app-run-marker.json`，
/// 以及 Codex MultiRouter 的 `codex-router.log`。`crash.log` 位于同级配置目录。
#[tauri::command]
pub async fn open_log_dir(app: AppHandle) -> Result<bool, String> {
    let log_dir = super::run_command_blocking(|| {
        let log_dir = crate::app_exit_monitor::log_dir_path();
        if !log_dir.exists() {
            std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
        }
        Ok(log_dir.to_string_lossy().to_string())
    })
    .await?;

    app.opener()
        .open_path(log_dir, None::<String>)
        .map_err(|e| format!("打开日志目录失败: {e}"))?;
    Ok(true)
}
