#![allow(non_snake_case)]

use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::app_config::AppType;
use crate::codex_config;
use crate::config::{self, get_claude_settings_path, ConfigStatus};
use crate::error::AppError;
use crate::services::provider::{
    sanitize_codex_common_config_snippet, CodexCommonConfigEdit, ProviderService,
};
use crate::settings;
use crate::store::AppState;

#[tauri::command]
pub async fn get_claude_config_status() -> Result<ConfigStatus, String> {
    super::run_command_blocking(|| Ok(config::get_claude_config_status())).await
}

use std::str::FromStr;

fn invalid_json_format_error(error: serde_json::Error) -> String {
    let lang = settings::get_settings()
        .language
        .unwrap_or_else(|| "zh".to_string());

    match lang.as_str() {
        "en" => format!("Invalid JSON format: {error}"),
        "ja" => format!("JSON形式が無効です: {error}"),
        _ => format!("无效的 JSON 格式: {error}"),
    }
}

fn invalid_toml_format_error(error: toml_edit::TomlError) -> String {
    let lang = settings::get_settings()
        .language
        .unwrap_or_else(|| "zh".to_string());

    match lang.as_str() {
        "en" => format!("Invalid TOML format: {error}"),
        "ja" => format!("TOML形式が無効です: {error}"),
        _ => format!("无效的 TOML 格式: {error}"),
    }
}

fn validate_common_config_snippet(app_type: &str, snippet: &str) -> Result<(), String> {
    if snippet.trim().is_empty() {
        return Ok(());
    }

    match app_type {
        "claude" | "gemini" | "omo" | "omo-slim" => {
            serde_json::from_str::<serde_json::Value>(snippet)
                .map_err(invalid_json_format_error)?;
        }
        "codex" => {
            snippet
                .parse::<toml_edit::DocumentMut>()
                .map_err(invalid_toml_format_error)?;
        }
        _ => {}
    }

    Ok(())
}

#[tauri::command]
pub async fn get_config_status(
    app_handle: AppHandle,
    state: State<'_, AppState>,
    app: String,
) -> Result<ConfigStatus, String> {
    let app_type = AppType::from_str(&app).map_err(|e| e.to_string())?;
    let proxy_running = if app_type == AppType::ClaudeDesktop {
        state.proxy_service.is_running().await
    } else {
        false
    };

    super::run_app_state_blocking(&app_handle, move |state| match app_type {
        AppType::Claude => Ok(config::get_claude_config_status()),
        AppType::ClaudeDesktop => {
            let status = crate::claude_desktop_config::get_status(state.db.as_ref(), proxy_running)
                .map_err(|e| e.to_string())?;
            Ok(ConfigStatus {
                exists: status.configured,
                path: status.config_library_path.unwrap_or_default(),
            })
        }
        AppType::Codex => {
            let auth_path = codex_config::get_codex_auth_path();
            let config_text = codex_config::read_codex_config_text().unwrap_or_default();
            let exists = auth_path.exists() || !config_text.trim().is_empty();
            let path = codex_config::get_codex_config_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::Gemini => {
            let env_path = crate::gemini_config::get_gemini_env_path();
            let exists = env_path.exists();
            let path = crate::gemini_config::get_gemini_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::GrokBuild => {
            let config_path = crate::grok_config::get_grok_config_path();
            let exists = config_path.exists();
            let path = crate::grok_config::get_grok_config_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::OpenCode => {
            let config_path = crate::opencode_config::get_opencode_config_path();
            let exists = config_path.exists();
            let path = crate::opencode_config::get_opencode_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::OpenClaw => {
            let config_path = crate::openclaw_config::get_openclaw_config_path();
            let exists = config_path.exists();
            let path = crate::openclaw_config::get_openclaw_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::Hermes => {
            let config_path = crate::hermes_config::get_hermes_config_path();
            let exists = config_path.exists();
            let path = crate::hermes_config::get_hermes_dir()
                .to_string_lossy()
                .to_string();

            Ok(ConfigStatus { exists, path })
        }
        AppType::Pi => {
            let config_path = crate::pi_config::get_pi_models_path().map_err(|e| e.to_string())?;
            let path = crate::pi_config::get_pi_agent_dir()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string();
            Ok(ConfigStatus {
                exists: config_path.exists(),
                path,
            })
        }
    })
    .await
}

#[tauri::command]
pub async fn get_claude_code_config_path() -> Result<String, String> {
    super::run_command_blocking(|| Ok(get_claude_settings_path().to_string_lossy().to_string()))
        .await
}

#[tauri::command]
pub async fn get_config_dir(app: String) -> Result<String, String> {
    super::run_command_blocking(move || {
        let dir = match AppType::from_str(&app).map_err(|e| e.to_string())? {
            AppType::Claude => config::get_claude_config_dir(),
            AppType::ClaudeDesktop => crate::claude_desktop_config::get_config_library_path()
                .map_err(|e| e.to_string())?,
            AppType::Codex => codex_config::get_codex_config_dir(),
            AppType::Gemini => crate::gemini_config::get_gemini_dir(),
            AppType::GrokBuild => crate::grok_config::get_grok_config_dir(),
            AppType::OpenCode => crate::opencode_config::get_opencode_dir(),
            AppType::OpenClaw => crate::openclaw_config::get_openclaw_dir(),
            AppType::Hermes => crate::hermes_config::get_hermes_dir(),
            AppType::Pi => crate::pi_config::get_pi_agent_dir().map_err(|e| e.to_string())?,
        };

        Ok(dir.to_string_lossy().to_string())
    })
    .await
}

#[tauri::command]
pub async fn open_config_folder(handle: AppHandle, app: String) -> Result<bool, String> {
    super::run_command_blocking(move || {
        let config_dir = match AppType::from_str(&app).map_err(|e| e.to_string())? {
            AppType::Claude => config::get_claude_config_dir(),
            AppType::ClaudeDesktop => crate::claude_desktop_config::get_config_library_path()
                .map_err(|e| e.to_string())?,
            AppType::Codex => codex_config::get_codex_config_dir(),
            AppType::Gemini => crate::gemini_config::get_gemini_dir(),
            AppType::GrokBuild => crate::grok_config::get_grok_config_dir(),
            AppType::OpenCode => crate::opencode_config::get_opencode_dir(),
            AppType::OpenClaw => crate::openclaw_config::get_openclaw_dir(),
            AppType::Hermes => crate::hermes_config::get_hermes_dir(),
            AppType::Pi => crate::pi_config::get_pi_agent_dir().map_err(|e| e.to_string())?,
        };

        if !config_dir.exists() {
            std::fs::create_dir_all(&config_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        }

        handle
            .opener()
            .open_path(config_dir.to_string_lossy().to_string(), None::<String>)
            .map_err(|e| format!("打开文件夹失败: {e}"))?;

        Ok(true)
    })
    .await
}

#[tauri::command]
pub async fn pick_directory(
    app: AppHandle,
    #[allow(non_snake_case)] defaultPath: Option<String>,
) -> Result<Option<String>, String> {
    let initial = defaultPath
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut builder = app.dialog().file();
        if let Some(path) = initial {
            builder = builder.set_directory(path);
        }
        builder.blocking_pick_folder()
    })
    .await
    .map_err(|e| format!("弹出目录选择器失败: {e}"))?;

    match result {
        Some(file_path) => {
            let resolved = file_path
                .simplified()
                .into_path()
                .map_err(|e| format!("解析选择的目录失败: {e}"))?;
            Ok(Some(resolved.to_string_lossy().to_string()))
        }
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn get_app_config_path() -> Result<String, String> {
    super::run_command_blocking(|| {
        let config_path = config::get_app_config_path();
        Ok(config_path.to_string_lossy().to_string())
    })
    .await
}

#[tauri::command]
pub async fn open_app_config_folder(handle: AppHandle) -> Result<bool, String> {
    super::run_command_blocking(move || {
        let config_dir = config::get_app_config_dir();

        if !config_dir.exists() {
            std::fs::create_dir_all(&config_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        }

        handle
            .opener()
            .open_path(config_dir.to_string_lossy().to_string(), None::<String>)
            .map_err(|e| format!("打开文件夹失败: {e}"))?;

        Ok(true)
    })
    .await
}

#[tauri::command]
pub async fn get_claude_common_config_snippet(
    app_handle: AppHandle,
) -> Result<Option<String>, String> {
    super::run_app_state_blocking(&app_handle, |state| {
        state
            .db
            .get_config_snippet("claude")
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn set_claude_common_config_snippet(
    snippet: String,
    app_handle: AppHandle,
) -> Result<(), String> {
    super::run_app_state_blocking(&app_handle, move |state| {
        let is_cleared = snippet.trim().is_empty();

        if !is_cleared {
            serde_json::from_str::<serde_json::Value>(&snippet)
                .map_err(invalid_json_format_error)?;
        }

        let value = if is_cleared { None } else { Some(snippet) };

        state
            .db
            .set_config_snippet("claude", value)
            .map_err(|e| e.to_string())?;
        state
            .db
            .set_config_snippet_cleared("claude", is_cleared)
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn get_common_config_snippet(
    app_type: String,
    app_handle: AppHandle,
) -> Result<Option<String>, String> {
    super::run_app_state_blocking(&app_handle, move |state| {
        state
            .db
            .get_config_snippet(&app_type)
            .map_err(|e| e.to_string())
    })
    .await
}

/// 对前端编辑器里的 config.toml 文本做通用配置片段的合并/剥离。
/// 放后端是为了走 toml_edit（保注释、保键序）；前端 smol-toml 的
/// 整文档重序列化会破坏用户手写格式。
#[tauri::command]
pub async fn update_toml_common_config_snippet(
    config_toml: String,
    snippet_toml: String,
    enabled: bool,
) -> Result<String, String> {
    super::run_command_blocking(move || {
        crate::services::provider::update_toml_common_config_snippet(
            &config_toml,
            &snippet_toml,
            enabled,
        )
        .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn set_common_config_snippet(
    app_type: String,
    snippet: String,
    app_handle: AppHandle,
) -> Result<(), String> {
    super::run_app_state_blocking(&app_handle, move |state| {
        set_common_config_snippet_with_sync(state, app_type, snippet, |state, app, edit| {
            if let Some(edit) = edit {
                ProviderService::sync_current_codex_provider_after_common_config_edit(state, edit)
            } else {
                ProviderService::sync_current_provider_for_app(state, app)
            }
        })
    })
    .await
}

fn set_common_config_snippet_with_sync(
    state: &AppState,
    app_type: String,
    snippet: String,
    sync_current_provider: impl FnOnce(
        &AppState,
        AppType,
        Option<&CodexCommonConfigEdit>,
    ) -> Result<(), AppError>,
) -> Result<(), String> {
    // Legacy migration can rewrite provider rows, and sync publishes for the
    // active provider. Serialize both with Provider Set commits and switches.
    let is_codex = app_type == AppType::Codex.as_str();
    let _commit_guard = is_codex.then(|| state.lock_codex_provider_set_commit());
    let _switch_guard = is_codex.then(|| ProviderService::lock_codex_provider_switch(state));

    let requested_clear = snippet.trim().is_empty();
    let previous_rows = if is_codex {
        state.db.get_config_snippet_rows(&app_type)
    } else {
        state
            .db
            .get_config_snippet(&app_type)
            .map(|value| (value, None))
    }
    .map_err(|e| e.to_string())?;
    let old_snippet = previous_rows.0.as_deref();

    validate_common_config_snippet(&app_type, &snippet)?;

    // Persist Codex common config in its canonical, provider-agnostic form.
    // Native routing fields must not leak between provider switches or reloads.
    let snippet = if is_codex && !requested_clear {
        sanitize_codex_common_config_snippet(&snippet).map_err(|e| e.to_string())?
    } else {
        snippet
    };
    // Sanitization can remove every key when the caller submits only
    // provider-owned Codex routing fields (for example `profile` or
    // `chatgpt_base_url`). Persist that result as the canonical cleared
    // state instead of storing an empty string with a false marker.
    let is_cleared = requested_clear || (is_codex && snippet.trim().is_empty());
    let value = if is_cleared { None } else { Some(snippet) };
    let edit = is_codex
        .then(|| CodexCommonConfigEdit::new(old_snippet, value.as_deref()))
        .transpose()
        .map_err(|e| e.to_string())?;

    if matches!(app_type.as_str(), "claude" | "codex" | "gemini") {
        if let Some(legacy_snippet) = old_snippet.filter(|value| !value.trim().is_empty()) {
            let app = AppType::from_str(&app_type).map_err(|e| e.to_string())?;
            ProviderService::migrate_legacy_common_config_usage(state, app, legacy_snippet)
                .map_err(|e| e.to_string())?;
        }
    }

    if let Some(edit) = edit.as_ref() {
        let saved_rows = (value, is_cleared.then(|| "true".to_owned()));
        if !state
            .db
            .compare_and_set_config_snippet_rows(&app_type, &previous_rows, &saved_rows)
            .map_err(|e| e.to_string())?
        {
            return Err("Codex Common Config changed while saving; reload and retry".to_owned());
        }
        return match sync_current_provider(state, AppType::Codex, Some(edit)) {
            Ok(()) => Ok(()),
            Err(sync_error) => {
                // Projection reads the newly published settings. On failure, restore
                // the database baseline so the same save can replay removals as well
                // as additions. This does not roll back already-written live files.
                match state
                    .db
                    .compare_and_set_config_snippet_rows(&app_type, &saved_rows, &previous_rows)
                {
                    Ok(true) => Err(sync_error.to_string()),
                    Ok(false) => Err(format!(
                        "{sync_error}; Codex Common Config changed during sync and was not restored"
                    )),
                    Err(restore_error) => Err(format!(
                        "{sync_error}; failed to restore previous Codex Common Config: {restore_error}"
                    )),
                }
            }
        };
    }

    state
        .db
        .set_config_snippet(&app_type, value)
        .map_err(|e| e.to_string())?;
    state
        .db
        .set_config_snippet_cleared(&app_type, is_cleared)
        .map_err(|e| e.to_string())?;

    if matches!(app_type.as_str(), "claude" | "gemini") {
        let app = AppType::from_str(&app_type).map_err(|e| e.to_string())?;
        sync_current_provider(state, app, None).map_err(|e| e.to_string())?;
    }

    if app_type == "omo"
        && state
            .db
            .get_current_omo_provider("opencode", "omo")
            .map_err(|e| e.to_string())?
            .is_some()
    {
        crate::services::OmoService::write_config_to_file(state, &crate::services::omo::STANDARD)
            .map_err(|e| e.to_string())?;
    }
    if app_type == "omo-slim"
        && state
            .db
            .get_current_omo_provider("opencode", "omo-slim")
            .map_err(|e| e.to_string())?
            .is_some()
    {
        crate::services::OmoService::write_config_to_file(state, &crate::services::omo::SLIM)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        get_app_config_path, get_claude_code_config_path, get_claude_common_config_snippet,
        get_claude_config_status, get_common_config_snippet, set_common_config_snippet_with_sync,
        update_toml_common_config_snippet, validate_common_config_snippet,
    };
    use std::future::Future;
    use tauri::AppHandle;

    fn assert_async_command<T, F>(_: impl FnOnce() -> F)
    where
        F: Future<Output = Result<T, String>> + Send,
    {
    }

    fn assert_app_command<T, F>(_: impl FnOnce(AppHandle) -> F)
    where
        F: Future<Output = Result<T, String>> + Send,
    {
    }

    fn assert_app_string_command<T, F>(_: impl FnOnce(String, AppHandle) -> F)
    where
        F: Future<Output = Result<T, String>> + Send,
    {
    }

    #[test]
    fn config_reads_and_transforms_use_async_dispatch() {
        assert_async_command(get_claude_config_status);
        assert_async_command(get_claude_code_config_path);
        assert_async_command(get_app_config_path);
        assert_app_command(get_claude_common_config_snippet);
        assert_app_string_command(get_common_config_snippet);
        assert_async_command(|| {
            update_toml_common_config_snippet(String::new(), String::new(), false)
        });
    }

    #[test]
    fn validate_common_config_snippet_accepts_comment_only_codex_snippet() {
        validate_common_config_snippet("codex", "# comment only\n")
            .expect("comment-only codex snippet should be valid");
    }

    #[test]
    fn codex_common_config_persists_canonical_provider_agnostic_snippet() {
        use crate::{database::Database, store::AppState};
        use std::sync::Arc;

        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let snippet = r#"
profile = "work"
chatgpt_base_url = "https://example.invalid"
oss_provider = "local"
disable_response_storage = true
[profiles.work]
model = "provider-model"
[features]
goals = false
"#;

        set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            snippet.to_owned(),
            |_, _, _| Ok(()),
        )
        .expect("canonical Codex common config save should succeed");

        let saved = state
            .db
            .get_config_snippet("codex")
            .unwrap()
            .expect("saved snippet");
        let parsed: toml::Value = toml::from_str(&saved).expect("canonical TOML");
        assert!(parsed.get("profile").is_none());
        assert!(parsed.get("profiles").is_none());
        assert!(parsed.get("chatgpt_base_url").is_none());
        assert!(parsed.get("oss_provider").is_none());
        assert_eq!(parsed["disable_response_storage"].as_bool(), Some(true));
        assert_eq!(parsed["features"]["goals"].as_bool(), Some(false));
    }
    #[test]
    fn codex_common_config_provider_only_snippet_persists_as_cleared() {
        use crate::{database::Database, store::AppState};
        use std::sync::Arc;

        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let snippet = r#"
profile = "work"
chatgpt_base_url = "https://example.invalid"
oss_provider = "local"
[profiles.work]
model = "provider-model"
"#;

        set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            snippet.to_owned(),
            |state, _, _| {
                assert_eq!(
                    state.db.get_config_snippet_rows("codex").unwrap(),
                    (None, Some("true".to_owned()))
                );
                Ok(())
            },
        )
        .expect("provider-only Codex snippet should persist as cleared");

        assert_eq!(
            state.db.get_config_snippet_rows("codex").unwrap(),
            (None, Some("true".to_owned()))
        );
    }

    #[test]
    fn validate_common_config_snippet_rejects_invalid_codex_snippet() {
        let err = validate_common_config_snippet("codex", "[broken")
            .expect_err("invalid codex snippet should be rejected");
        assert!(
            err.contains("TOML") || err.contains("toml") || err.contains("格式"),
            "expected TOML validation error, got {err}"
        );
    }

    #[test]
    fn codex_common_config_failed_sync_preserves_changed_and_removed_keys_on_retry() {
        use crate::{database::Database, error::AppError, store::AppState};
        use std::sync::Arc;

        const OLD: &str = "model_verbosity = \"medium\"\n[features]\ngoals = false\n";
        const NEW: &str = "model_verbosity = \"low\"\n";
        const SYNC_ERROR: &str = "simulated Codex live sync failure";
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        state
            .db
            .set_config_snippet("codex", Some(OLD.into()))
            .unwrap();
        // A raw false marker has the same meaning as absence but must be restored as-is.
        state
            .db
            .set_setting("common_config_codex_cleared", "false")
            .unwrap();
        let prior = (Some(OLD.to_owned()), Some("false".to_owned()));
        let published = (Some(NEW.to_owned()), None);

        let err = set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            NEW.to_owned(),
            |state, _, _| {
                assert_eq!(
                    state.db.get_config_snippet_rows("codex").unwrap(),
                    published
                );
                Err(AppError::Message(SYNC_ERROR.to_owned()))
            },
        )
        .unwrap_err();
        assert_eq!(err, SYNC_ERROR);
        assert_eq!(state.db.get_config_snippet_rows("codex").unwrap(), prior);

        set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            NEW.to_owned(),
            |_, _, edit| {
                let live = edit.unwrap().apply(OLD)?;
                let parsed: toml::Value = toml::from_str(&live).unwrap();
                assert_eq!(parsed["model_verbosity"].as_str(), Some("low"));
                assert!(parsed.get("features").is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            state.db.get_config_snippet_rows("codex").unwrap(),
            published
        );
    }

    #[test]
    fn codex_common_config_failed_clear_restores_snippet_and_absent_marker() {
        use crate::{database::Database, error::AppError, store::AppState};
        use std::sync::Arc;

        const OLD: &str = "model_verbosity = \"medium\"\n";
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        state
            .db
            .set_config_snippet("codex", Some(OLD.into()))
            .unwrap();
        let err = set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            " ".to_owned(),
            |state, _, _| {
                assert_eq!(
                    state.db.get_config_snippet_rows("codex").unwrap(),
                    (None, Some("true".to_owned()))
                );
                Err(AppError::Message("simulated clear sync failure".to_owned()))
            },
        )
        .unwrap_err();
        assert_eq!(err, "simulated clear sync failure");
        assert_eq!(
            state.db.get_config_snippet_rows("codex").unwrap(),
            (Some(OLD.to_owned()), None)
        );
    }

    #[test]
    fn codex_common_config_failed_sync_does_not_clobber_a_concurrent_marker_edit() {
        use crate::{database::Database, error::AppError, store::AppState};
        use std::sync::Arc;

        const NEW: &str = "model_verbosity = \"low\"\n";
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let err = set_common_config_snippet_with_sync(
            &state,
            "codex".to_owned(),
            NEW.to_owned(),
            |state, _, _| {
                // Model a writer that doesn't hold the provider set / switch locks.
                state.db.set_config_snippet_cleared("codex", true)?;
                Err(AppError::Message("simulated sync failure".to_owned()))
            },
        )
        .unwrap_err();
        assert!(err.contains("simulated sync failure"));
        assert!(err.contains("changed during sync and was not restored"));
        assert_eq!(
            state.db.get_config_snippet_rows("codex").unwrap(),
            (Some(NEW.to_owned()), Some("true".to_owned()))
        );
    }

    #[tokio::test]
    async fn codex_common_config_holds_the_switch_lock_through_live_sync() {
        use crate::app_config::AppType;
        use crate::database::Database;
        use crate::services::provider::block_on_tauri_runtime;
        use crate::store::AppState;
        use std::sync::Arc;
        use std::time::Duration;

        const SNIPPET: &str = "model_verbosity = \"low\"\n";
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let switch_guard = state.proxy_service.lock_switch_for_app("codex").await;
        let worker_state = state.clone();
        let (starting_tx, starting_rx) = tokio::sync::oneshot::channel();
        let mut worker = tokio::task::spawn_blocking(move || {
            starting_tx.send(()).unwrap();
            set_common_config_snippet_with_sync(
                &worker_state,
                "codex".to_owned(),
                SNIPPET.to_owned(),
                |state, app, edit| {
                    assert_eq!(app, AppType::Codex);
                    let live = edit
                        .expect("the sync receives the explicit edit")
                        .apply(r#"model_verbosity = "medium""#)
                        .expect("apply the edit to the current candidate");
                    let parsed: toml::Value = toml::from_str(&live).unwrap();
                    assert_eq!(parsed["model_verbosity"].as_str(), Some("low"));
                    assert!(block_on_tauri_runtime(
                        state.proxy_service.is_switch_in_progress_for_app("codex")
                    ));
                    assert_eq!(
                        state.db.get_config_snippet("codex").unwrap().as_deref(),
                        Some(SNIPPET)
                    );
                    Ok(())
                },
            )
        });
        starting_rx.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(40), &mut worker)
            .await
            .is_err());
        assert_eq!(state.db.get_config_snippet("codex").unwrap(), None);

        drop(switch_guard);
        tokio::time::timeout(Duration::from_secs(3), worker)
            .await
            .expect("snippet save should complete after the switch")
            .unwrap()
            .unwrap();
    }
}

#[tauri::command]
pub async fn extract_common_config_snippet(
    appType: String,
    settingsConfig: Option<String>,
    app_handle: AppHandle,
) -> Result<String, String> {
    let app = AppType::from_str(&appType).map_err(|e| e.to_string())?;

    if let Some(settings_config) = settingsConfig.filter(|s| !s.trim().is_empty()) {
        return super::run_command_blocking(move || {
            let settings: serde_json::Value =
                serde_json::from_str(&settings_config).map_err(invalid_json_format_error)?;

            crate::services::provider::ProviderService::extract_common_config_snippet_from_settings(
                app, &settings,
            )
            .map_err(|e| e.to_string())
        })
        .await;
    }

    super::run_app_state_blocking(&app_handle, move |state| {
        crate::services::provider::ProviderService::extract_common_config_snippet(state, app)
            .map_err(|e| e.to_string())
    })
    .await
}
