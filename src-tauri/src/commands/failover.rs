//! 故障转移队列命令
//!
//! 管理代理模式下的故障转移队列（基于 providers 表的 in_failover_queue 字段）

use crate::app_config::AppType;
use crate::database::FailoverQueueItem;
use crate::error::AppError;
use crate::provider::Provider;
use crate::store::AppState;
use tauri::Emitter;

fn ensure_failover_supported(app_type: &str) -> Result<AppType, String> {
    crate::services::proxy::parse_local_proxy_app(app_type)
}

/// 获取故障转移队列
#[tauri::command]
pub async fn get_failover_queue(
    app: tauri::AppHandle,
    app_type: String,
) -> Result<Vec<FailoverQueueItem>, String> {
    ensure_failover_supported(&app_type)?;
    crate::commands::run_app_state_blocking(&app, move |state| {
        state
            .db
            .get_failover_queue(&app_type)
            .map_err(|e| e.to_string())
    })
    .await
}

/// 获取可添加到故障转移队列的供应商（不在队列中的）
#[tauri::command]
pub async fn get_available_providers_for_failover(
    app: tauri::AppHandle,
    app_type: String,
) -> Result<Vec<Provider>, String> {
    ensure_failover_supported(&app_type)?;
    crate::commands::run_app_state_blocking(&app, move |state| {
        state
            .db
            .get_available_providers_for_failover(&app_type)
            .map_err(|e| e.to_string())
    })
    .await
}

/// 添加供应商到故障转移队列
#[tauri::command]
pub async fn add_to_failover_queue(
    state: tauri::State<'_, AppState>,
    app_type: String,
    provider_id: String,
) -> Result<(), String> {
    let app_type = ensure_failover_supported(&app_type)?;
    let _guard = state
        .proxy_service
        .lock_switch_for_app(app_type.as_str())
        .await;
    crate::commands::run_state_blocking(&state, move |state| {
        state
            .db
            .add_to_failover_queue(app_type.as_str(), &provider_id)
            .map_err(|e| e.to_string())
    })
    .await
}

fn queue_removal_error(error: AppError) -> String {
    match error {
        AppError::Localized {
            key: key @ "failover.last_provider",
            ..
        } => key.to_string(),
        other => other.to_string(),
    }
}

/// 从故障转移队列移除供应商
#[tauri::command]
pub async fn remove_from_failover_queue(
    state: tauri::State<'_, AppState>,
    app_type: String,
    provider_id: String,
) -> Result<(), String> {
    let app_type = ensure_failover_supported(&app_type)?;
    let _guard = state
        .proxy_service
        .lock_switch_for_app(app_type.as_str())
        .await;
    crate::commands::run_state_blocking(&state, move |state| {
        state
            .db
            .remove_from_failover_queue(app_type.as_str(), &provider_id)
            .map_err(queue_removal_error)
    })
    .await
}

/// 获取指定应用的自动故障转移开关状态（从 proxy_config 表读取）
#[tauri::command]
pub async fn get_auto_failover_enabled(
    app: tauri::AppHandle,
    app_type: String,
) -> Result<bool, String> {
    ensure_failover_supported(&app_type)?;
    crate::commands::run_app_state_blocking(&app, move |state| {
        state
            .db
            .try_get_proxy_flags_sync(&app_type)
            .map(|(_, auto_failover_enabled)| auto_failover_enabled)
            .map_err(|e| e.to_string())
    })
    .await
}

/// 设置指定应用的自动故障转移开关状态（写入 proxy_config 表）
///
/// 注意：关闭故障转移时不会清除队列，队列内容会保留供下次开启时使用
#[tauri::command]
pub async fn set_auto_failover_enabled(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_type: String,
    enabled: bool,
) -> Result<(), String> {
    let app_type = ensure_failover_supported(&app_type)?;
    log::info!(
        "[Failover] Setting auto_failover_enabled: app_type='{}', enabled={enabled}",
        app_type.as_str()
    );

    if let Some(activation) = apply_auto_failover_setting(&state, &app_type, enabled).await? {
        let event_data = serde_json::json!({
            "appType": app_type.as_str(),
            "providerId": activation.provider_id,
            "source": "failoverEnabled"
        });
        let _ = app.emit("provider-switched", event_data);

        // The tray displays the current provider, independent of the failover queue and flag.
        if activation.provider_changed {
            if let Err(error) = crate::commands::run_command_blocking(move || {
                crate::tray::refresh_tray_menu(&app);
                Ok(())
            })
            .await
            {
                log::warn!("[Failover] Failed to refresh the tray menu: {error}");
            }
        }
    }

    Ok(())
}

const TAKEOVER_REQUIRED: &str = "需要先启用该应用的代理接管，再开启故障转移";

#[derive(Debug, PartialEq, Eq)]
struct FailoverActivation {
    provider_id: String,
    provider_changed: bool,
}

async fn apply_auto_failover_setting(
    state: &AppState,
    app: &AppType,
    enabled: bool,
) -> Result<Option<FailoverActivation>, String> {
    let app_type = app.as_str();
    let _guard = state.proxy_service.lock_switch_for_app(app_type).await;
    let app_for_db = app.clone();

    if !enabled {
        crate::commands::run_state_blocking(state, move |state| {
            state
                .db
                .set_auto_failover_enabled(app_for_db.as_str(), false)
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await?;
        return Ok(None);
    }

    let (provider_id, seeded_queue) = crate::commands::run_state_blocking(state, move |state| {
        let app_type = app_for_db.as_str();
        let (takeover_enabled, _) = state
            .db
            .try_get_proxy_flags_sync(app_type)
            .map_err(|e| e.to_string())?;
        if !takeover_enabled {
            return Err(TAKEOVER_REQUIRED.to_string());
        }

        let queue = state
            .db
            .get_failover_queue(app_type)
            .map_err(|e| e.to_string())?;
        if let Some(first) = queue.into_iter().next() {
            return Ok((first.provider_id, false));
        }

        let current_id = crate::settings::get_effective_current_provider(&state.db, &app_for_db)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "故障转移队列为空，且未设置当前供应商，无法开启故障转移".to_string())?;
        state
            .db
            .add_to_failover_queue(app_type, &current_id)
            .map_err(|e| e.to_string())?;
        Ok((current_id, true))
    })
    .await?;

    let result = async {
        let outcome = state
            .proxy_service
            .hot_switch_provider_inner(app_type, &provider_id)
            .await?;
        let app_for_db = app.clone();
        crate::commands::run_state_blocking(state, move |state| {
            let updated = state
                .db
                .set_auto_failover_enabled(app_for_db.as_str(), true)
                .map_err(|e| e.to_string())?;
            updated
                .then_some(())
                .ok_or_else(|| TAKEOVER_REQUIRED.to_string())
        })
        .await?;
        Ok(outcome)
    }
    .await;
    match result {
        Ok(outcome) => Ok(Some(FailoverActivation {
            provider_id,
            provider_changed: outcome.logical_target_changed,
        })),
        Err(error) => {
            if seeded_queue {
                let app_for_db = app.clone();
                if let Err(cleanup_error) =
                    crate::commands::run_state_blocking(state, move |state| {
                        state
                            .db
                            .remove_from_failover_queue(app_for_db.as_str(), &provider_id)
                            .map_err(|e| e.to_string())
                    })
                    .await
                {
                    log::error!("[Failover] Failed to undo queue initialization: {cleanup_error}");
                }
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use std::sync::Arc;

    #[test]
    fn upstream_pi_failover_commands_reject_apps_without_local_proxy_support() {
        assert!(ensure_failover_supported("pi").is_err());
        assert!(ensure_failover_supported("opencode").is_err());
        assert_eq!(
            ensure_failover_supported("codex").expect("Codex supports failover"),
            crate::app_config::AppType::Codex
        );
    }

    #[tokio::test]
    async fn failover_last_provider_removal_preserves_queue_and_health() -> Result<(), AppError> {
        let db = Database::memory()?;
        for (app, id) in [("claude", "a"), ("claude", "b"), ("codex", "b")] {
            db.save_provider(
                app,
                &Provider::with_id(id.into(), id.into(), serde_json::json!({}), None),
            )?;
        }
        db.add_to_failover_queue("codex", "b")?;
        db.add_to_failover_queue("claude", "a")?;
        db.update_provider_health("a", "claude", true, None).await?;
        db.set_proxy_takeover_enabled("claude", true)?;
        assert!(db.set_auto_failover_enabled("claude", true)?);

        let error = db.remove_from_failover_queue("claude", "a").unwrap_err();
        assert_eq!(queue_removal_error(error), "failover.last_provider");
        let other = AppError::localized("other", "other", "other");
        let message = other.to_string();
        assert_eq!(queue_removal_error(other), message);
        assert!(db.clear_failover_queue("claude").is_err());
        assert!(db.is_in_failover_queue("claude", "a")?);
        assert_eq!(db.get_provider_health("claude")?.len(), 1);
        assert_eq!(db.try_get_proxy_flags_sync("claude")?, (true, true));

        db.add_to_failover_queue("claude", "b")?;
        db.remove_from_failover_queue("claude", "a")?;
        assert!(db.get_provider_health("claude")?.is_empty());
        assert_eq!(db.get_failover_queue("claude")?[0].provider_id, "b");
        assert!(db.set_auto_failover_enabled("claude", false)?);
        db.remove_from_failover_queue("claude", "b")?;
        assert!(db.get_failover_queue("claude")?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn enabling_failover_checks_takeover_after_waiting_for_a_switch() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let guard = state.proxy_service.lock_switch_for_app("claude").await;
        db.set_proxy_takeover_enabled("claude", true).unwrap();

        let enable = apply_auto_failover_setting(&state, &AppType::Claude, true);
        tokio::pin!(enable);
        assert!(futures::poll!(enable.as_mut()).is_pending());

        db.set_proxy_takeover_enabled("claude", false).unwrap();
        drop(guard);

        assert_eq!(enable.await, Err(TAKEOVER_REQUIRED.to_string()));
        assert_eq!(
            db.try_get_proxy_flags_sync("claude").unwrap(),
            (false, false)
        );
        assert!(db.get_failover_queue("claude").unwrap().is_empty());
    }

    #[tokio::test]
    async fn disabling_failover_waits_for_the_current_switch() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let guard = state.proxy_service.lock_switch_for_app("claude").await;
        db.set_proxy_takeover_enabled("claude", true).unwrap();
        assert!(db.set_auto_failover_enabled("claude", true).unwrap());

        let disable = apply_auto_failover_setting(&state, &AppType::Claude, false);
        tokio::pin!(disable);
        assert!(futures::poll!(disable.as_mut()).is_pending());
        assert_eq!(db.try_get_proxy_flags_sync("claude").unwrap(), (true, true));
        drop(guard);

        assert_eq!(disable.await, Ok(None));
        assert_eq!(
            db.try_get_proxy_flags_sync("claude").unwrap(),
            (true, false)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failover_enable_only_changes_the_tray_provider_for_a_new_target() {
        let _home = crate::config::TestHomeGuard::new();
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let app = AppType::Claude;
        let app_type = app.as_str();
        for id in ["a", "b"] {
            let provider = Provider::with_id(
                id.to_string(),
                format!("Provider {id}"),
                serde_json::json!({ "env": {} }),
                None,
            );
            db.save_provider(app_type, &provider).unwrap();
        }
        db.set_current_provider(app_type, "a").unwrap();
        db.set_proxy_takeover_enabled(app_type, true).unwrap();

        let activation = apply_auto_failover_setting(&state, &app, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(activation.provider_id, "a");
        assert!(!activation.provider_changed);
        assert!(db.is_in_failover_queue(app_type, "a").unwrap());

        assert_eq!(
            apply_auto_failover_setting(&state, &app, false).await,
            Ok(None)
        );
        db.remove_from_failover_queue(app_type, "a").unwrap();
        db.add_to_failover_queue(app_type, "b").unwrap();

        let activation = apply_auto_failover_setting(&state, &app, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(activation.provider_id, "b");
        assert!(activation.provider_changed);
        assert_eq!(
            db.get_current_provider(app_type).unwrap().as_deref(),
            Some("b")
        );
    }
}
