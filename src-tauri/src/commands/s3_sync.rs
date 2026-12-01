#![allow(non_snake_case)]

use serde_json::{json, Value};
use tauri::{AppHandle, State};

use crate::commands::sync_support::{attach_warning, post_sync_warning_from_result};
use crate::error::AppError;
use crate::services::s3_sync as s3_sync_service;
use crate::services::sync_protocol::run_with_sync_lock;
use crate::settings::{self, S3SyncSettings};
use crate::store::AppState;

fn persist_sync_error(settings: &mut S3SyncSettings, error: &AppError, source: &str) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some(source.to_string());
    let _ = settings::update_s3_sync_status(settings.status.clone());
}

fn s3_not_configured_error() -> String {
    AppError::localized(
        "s3.sync.not_configured",
        "未配置 S3 同步",
        "S3 sync is not configured.",
    )
    .to_string()
}

fn s3_sync_disabled_error() -> String {
    AppError::localized("s3.sync.disabled", "S3 同步未启用", "S3 sync is disabled.").to_string()
}

fn require_enabled_s3_settings() -> Result<S3SyncSettings, String> {
    let settings = settings::get_s3_sync_settings().ok_or_else(s3_not_configured_error)?;
    if !settings.enabled {
        return Err(s3_sync_disabled_error());
    }
    Ok(settings)
}

fn resolve_secret_for_request(
    mut incoming: S3SyncSettings,
    existing: Option<S3SyncSettings>,
    preserve_empty_secret: bool,
) -> S3SyncSettings {
    if let Some(existing_settings) = existing {
        if preserve_empty_secret && incoming.secret_access_key.is_empty() {
            incoming.secret_access_key = existing_settings.secret_access_key;
        }
    }
    incoming
}

#[cfg(test)]
fn s3_sync_mutex() -> &'static tokio::sync::Mutex<()> {
    s3_sync_service::sync_mutex()
}

async fn run_with_s3_settings<T, Fut>(
    operation: impl FnOnce(S3SyncSettings) -> Fut,
) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, String>>,
{
    run_with_sync_lock(async { operation(require_enabled_s3_settings()?).await }).await
}

fn map_sync_result<T, F>(result: Result<T, AppError>, on_error: F) -> Result<T, String>
where
    F: FnOnce(&AppError),
{
    match result {
        Ok(value) => Ok(value),
        Err(err) => {
            on_error(&err);
            Err(err.to_string())
        }
    }
}

#[tauri::command]
pub async fn s3_test_connection(
    settings: S3SyncSettings,
    #[allow(non_snake_case)] preserveEmptyPassword: Option<bool>,
) -> Result<Value, String> {
    run_with_sync_lock(async {
        let preserve_empty = preserveEmptyPassword.unwrap_or(true);
        let resolved =
            resolve_secret_for_request(settings, settings::get_s3_sync_settings(), preserve_empty);
        s3_sync_service::check_connection(&resolved)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "success": true,
            "message": "S3 connection ok"
        }))
    })
    .await
}

#[tauri::command]
pub async fn s3_sync_upload(state: State<'_, AppState>) -> Result<Value, String> {
    let db = state.db.clone();
    run_with_s3_settings(|mut settings| async move {
        let result = s3_sync_service::upload(&db, &mut settings).await;
        map_sync_result(result, |error| {
            persist_sync_error(&mut settings, error, "manual")
        })
    })
    .await
}

#[tauri::command]
pub async fn s3_sync_download(
    app: AppHandle,
    state: State<'_, AppState>,
    manifest_revision: String,
) -> Result<Value, String> {
    let state = state.inner().clone();
    let (result, post_sync) = run_with_s3_settings(|mut settings| async move {
        let result = s3_sync_service::download(&state, &mut settings, &manifest_revision).await;
        let restored = map_sync_result(result, |error| {
            persist_sync_error(&mut settings, error, "manual")
        })?;
        if let Err(error) =
            tauri::async_runtime::spawn_blocking(move || crate::tray::refresh_tray_menu(&app)).await
        {
            log::warn!("[S3] failed to run the tray refresh: {error}");
        }
        Ok(restored)
    })
    .await?;

    // Post-download sync is best-effort: snapshot restore has already succeeded.
    let warning = post_sync_warning_from_result(Ok(post_sync));
    if let Some(msg) = warning.as_ref() {
        log::warn!("[S3] post-download sync warning: {msg}");
    }
    Ok(attach_warning(result, warning))
}

#[tauri::command]
pub async fn s3_sync_save_settings(
    settings: S3SyncSettings,
    #[allow(non_snake_case)] passwordTouched: Option<bool>,
) -> Result<Value, String> {
    run_with_sync_lock(async {
        let resolved = save_sync_settings(settings, passwordTouched.unwrap_or(false))
            .map_err(|e| e.to_string())?;
        let connection_error = s3_sync_service::check_connection(&resolved)
            .await
            .err()
            .map(|error| error.to_string());
        Ok(json!({ "success": true, "connectionError": connection_error }))
    })
    .await
}

fn save_sync_settings(
    settings: S3SyncSettings,
    password_touched: bool,
) -> Result<S3SyncSettings, AppError> {
    settings::try_mutate_settings(|current| {
        let existing = current.s3_sync.clone();
        let mut resolved =
            resolve_secret_for_request(settings, existing.clone(), !password_touched);
        resolved.status = existing.map(|settings| settings.status).unwrap_or_default();
        resolved.normalize();
        resolved.validate()?;

        if resolved.enabled {
            if let Some(peer) = current.webdav_sync.as_mut() {
                peer.enabled = false;
                peer.auto_sync = false;
            }
        }
        current.s3_sync = Some(resolved.clone());
        Ok(resolved)
    })
}

#[tauri::command]
pub async fn s3_sync_fetch_remote_info() -> Result<Value, String> {
    run_with_s3_settings(|settings| async move {
        let info = s3_sync_service::fetch_remote_info(&settings)
            .await
            .map_err(|e| e.to_string())?;
        Ok(info.unwrap_or(json!({ "empty": true })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        map_sync_result, persist_sync_error, require_enabled_s3_settings,
        resolve_secret_for_request, run_with_s3_settings, s3_sync_disabled_error, s3_sync_mutex,
        save_sync_settings,
    };
    use crate::config::TestHomeGuard;
    use crate::error::AppError;
    use crate::settings::{
        self, AppSettings, S3SyncSettings, WebDavSyncSettings, WebDavSyncStatus,
    };
    use serial_test::serial;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn s3_sync_mutex_is_singleton() {
        let a = s3_sync_mutex() as *const _;
        let b = s3_sync_mutex() as *const _;
        assert_eq!(a, b);
    }

    #[tokio::test]
    #[serial]
    async fn s3_sync_mutex_serializes_concurrent_access() {
        let guard = s3_sync_mutex().lock().await;
        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_bg = Arc::clone(&acquired);

        let waiter = tokio::spawn(async move {
            let _inner_guard = s3_sync_mutex().lock().await;
            acquired_bg.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!acquired.load(Ordering::SeqCst));

        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("background task should complete after lock release")
            .expect("background task should not panic");

        assert!(acquired.load(Ordering::SeqCst));
    }

    #[tokio::test]
    #[serial]
    async fn map_sync_result_runs_error_handler_under_lock() {
        let _home = TestHomeGuard::new();
        settings::set_s3_sync_settings(Some(S3SyncSettings {
            enabled: true,
            region: "us-east-1".to_string(),
            bucket: "example-bucket".to_string(),
            ..S3SyncSettings::default()
        }))
        .expect("seed enabled S3 settings");

        let mapped = run_with_s3_settings(|mut settings| async move {
            map_sync_result(
                Err::<(), _>(AppError::Config("boom".to_string())),
                |error| {
                    assert!(s3_sync_mutex().try_lock().is_err());
                    persist_sync_error(&mut settings, error, "manual");
                },
            )
        })
        .await;

        assert!(mapped.is_err());
        let saved = settings::get_s3_sync_settings().expect("load S3 settings");
        assert_eq!(saved.status.last_error_source.as_deref(), Some("manual"));
    }

    #[tokio::test]
    #[serial]
    async fn queued_operation_rejects_s3_disabled_while_waiting() {
        let _home = TestHomeGuard::new();
        let draft = S3SyncSettings {
            enabled: true,
            region: "us-east-1".to_string(),
            bucket: "example-bucket".to_string(),
            access_key_id: "fixture-access-key".to_string(),
            secret_access_key: "fixture-secret".to_string(),
            ..S3SyncSettings::default()
        };
        let guard = s3_sync_mutex().lock().await;
        save_sync_settings(draft.clone(), true).expect("enable S3");

        let mut queued = Box::pin(run_with_s3_settings(|_| async { Ok(()) }));
        assert!(futures::poll!(queued.as_mut()).is_pending());

        save_sync_settings(
            S3SyncSettings {
                enabled: false,
                ..draft
            },
            true,
        )
        .expect("disable S3");
        drop(guard);

        assert_eq!(queued.await, Err(s3_sync_disabled_error()));
    }

    #[test]
    fn resolve_secret_for_request_preserves_existing_when_requested() {
        let incoming = S3SyncSettings {
            region: "us-east-1".to_string(),
            bucket: "my-bucket".to_string(),
            access_key_id: "AKID".to_string(),
            secret_access_key: String::new(),
            ..S3SyncSettings::default()
        };
        let existing = Some(S3SyncSettings {
            secret_access_key: "SECRET".to_string(),
            ..S3SyncSettings::default()
        });
        let resolved = resolve_secret_for_request(incoming, existing, true);
        assert_eq!(resolved.secret_access_key, "SECRET");
    }

    #[test]
    fn resolve_secret_for_request_allows_explicit_empty_secret() {
        let incoming = S3SyncSettings {
            region: "us-east-1".to_string(),
            bucket: "my-bucket".to_string(),
            access_key_id: "AKID".to_string(),
            secret_access_key: String::new(),
            ..S3SyncSettings::default()
        };
        let existing = Some(S3SyncSettings {
            secret_access_key: "SECRET".to_string(),
            ..S3SyncSettings::default()
        });
        let resolved = resolve_secret_for_request(incoming, existing, false);
        assert!(resolved.secret_access_key.is_empty());
    }

    #[test]
    #[serial]
    fn saving_s3_switches_transports_only_for_a_valid_enabled_destination() {
        let _home = crate::config::TestHomeGuard::new();
        let draft = S3SyncSettings {
            enabled: true,
            region: "us-east-1".to_string(),
            bucket: "example-bucket".to_string(),
            access_key_id: "example-key-id".to_string(),
            ..S3SyncSettings::default()
        };
        settings::update_settings(AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                enabled: true,
                auto_sync: true,
                base_url: "https://dav.example.com/".to_string(),
                username: "alice".to_string(),
                password: "fixture-webdav-credential".to_string(),
                status: WebDavSyncStatus {
                    last_sync_at: Some(10),
                    ..Default::default()
                },
                ..WebDavSyncSettings::default()
            }),
            s3_sync: Some(S3SyncSettings {
                enabled: false,
                secret_access_key: "fixture-s3-credential".to_string(),
                status: WebDavSyncStatus {
                    last_sync_at: Some(20),
                    ..Default::default()
                },
                ..draft.clone()
            }),
            ..AppSettings::default()
        })
        .expect("seed both transport configurations");

        assert!(save_sync_settings(draft.clone(), true).is_err());
        settings::reload_settings().expect("reload settings after rejected switch");
        assert!(settings::get_webdav_sync_settings().unwrap().enabled);
        let previous_s3 = settings::get_s3_sync_settings().unwrap();
        assert!(!previous_s3.enabled);
        assert_eq!(previous_s3.secret_access_key, "fixture-s3-credential");

        let disabled = S3SyncSettings {
            enabled: false,
            ..draft.clone()
        };
        save_sync_settings(disabled, false).expect("save disabled S3");
        assert!(settings::get_webdav_sync_settings().unwrap().enabled);

        let resolved = save_sync_settings(draft, false).expect("switch to S3");
        assert_eq!(resolved.secret_access_key, "fixture-s3-credential");
        assert_eq!(resolved.status.last_sync_at, Some(20));
        settings::reload_settings().expect("reload settings after switch");
        let webdav = settings::get_webdav_sync_settings().unwrap();
        let s3 = settings::get_s3_sync_settings().unwrap();
        assert!(s3.enabled);
        assert!(!webdav.enabled);
        assert!(!webdav.auto_sync);
        assert_eq!(webdav.base_url, "https://dav.example.com/");
        assert_eq!(webdav.password, "fixture-webdav-credential");
        assert_eq!(webdav.status.last_sync_at, Some(10));
    }

    #[test]
    #[serial]
    fn persist_sync_error_updates_status_without_overwriting_credentials() {
        let _home = TestHomeGuard::new();
        let mut current = S3SyncSettings {
            enabled: true,
            region: "us-east-1".to_string(),
            bucket: "my-bucket".to_string(),
            access_key_id: "AKID".to_string(),
            secret_access_key: "SECRET".to_string(),
            remote_root: "cc-switch-sync".to_string(),
            profile: "default".to_string(),
            ..S3SyncSettings::default()
        };
        crate::settings::set_s3_sync_settings(Some(current.clone())).expect("seed s3 settings");

        persist_sync_error(
            &mut current,
            &crate::error::AppError::Config("boom".to_string()),
            "manual",
        );

        let after = crate::settings::get_s3_sync_settings().expect("read s3 settings");
        assert_eq!(after.region, "us-east-1");
        assert_eq!(after.bucket, "my-bucket");
        assert_eq!(after.access_key_id, "AKID");
        assert_eq!(after.secret_access_key, "SECRET");
        assert_eq!(after.remote_root, "cc-switch-sync");
        assert_eq!(after.profile, "default");
        assert!(
            after
                .status
                .last_error
                .as_deref()
                .unwrap_or_default()
                .contains("boom"),
            "status error should be updated"
        );
        assert_eq!(after.status.last_error_source.as_deref(), Some("manual"));
    }

    #[test]
    #[serial]
    fn require_enabled_s3_settings_rejects_disabled_config() {
        let _home = TestHomeGuard::new();
        crate::settings::set_s3_sync_settings(Some(S3SyncSettings {
            enabled: false,
            region: "us-east-1".to_string(),
            bucket: "my-bucket".to_string(),
            access_key_id: "AKID".to_string(),
            secret_access_key: "SECRET".to_string(),
            ..S3SyncSettings::default()
        }))
        .expect("seed disabled s3 settings");

        let err = require_enabled_s3_settings().expect_err("disabled settings should fail");
        assert!(
            err.contains("disabled") || err.contains("未启用"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[serial]
    fn require_enabled_s3_settings_returns_settings_when_enabled() {
        let _home = TestHomeGuard::new();
        crate::settings::set_s3_sync_settings(Some(S3SyncSettings {
            enabled: true,
            region: "us-east-1".to_string(),
            bucket: "my-bucket".to_string(),
            access_key_id: "AKID".to_string(),
            secret_access_key: "SECRET".to_string(),
            ..S3SyncSettings::default()
        }))
        .expect("seed enabled s3 settings");

        let settings = require_enabled_s3_settings().expect("enabled settings should be accepted");
        assert!(settings.enabled);
        assert_eq!(settings.region, "us-east-1");
    }
}
