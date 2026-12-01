#![allow(non_snake_case)]

use serde_json::{json, Value};
use tauri::{AppHandle, State};

use crate::commands::sync_support::{attach_warning, post_sync_warning_from_result};
use crate::error::AppError;
use crate::services::sync_protocol::run_with_sync_lock;
use crate::services::webdav_sync as webdav_sync_service;
use crate::settings::{self, WebDavSyncSettings};
use crate::store::AppState;

fn persist_sync_error(settings: &mut WebDavSyncSettings, error: &AppError, source: &str) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some(source.to_string());
    let _ = settings::update_webdav_sync_status(settings.status.clone());
}

fn webdav_not_configured_error() -> String {
    AppError::localized(
        "webdav.sync.not_configured",
        "未配置 WebDAV 同步",
        "WebDAV sync is not configured.",
    )
    .to_string()
}

fn webdav_sync_disabled_error() -> String {
    AppError::localized(
        "webdav.sync.disabled",
        "WebDAV 同步未启用",
        "WebDAV sync is disabled.",
    )
    .to_string()
}

fn require_enabled_webdav_settings() -> Result<WebDavSyncSettings, String> {
    let settings = settings::get_webdav_sync_settings().ok_or_else(webdav_not_configured_error)?;
    if !settings.enabled {
        return Err(webdav_sync_disabled_error());
    }
    Ok(settings)
}

fn resolve_password_for_request(
    mut incoming: WebDavSyncSettings,
    existing: Option<WebDavSyncSettings>,
    preserve_empty_password: bool,
) -> WebDavSyncSettings {
    if let Some(existing_settings) = existing {
        if preserve_empty_password && incoming.password.is_empty() {
            incoming.password = existing_settings.password;
        }
    }
    incoming
}

#[cfg(test)]
fn webdav_sync_mutex() -> &'static tokio::sync::Mutex<()> {
    webdav_sync_service::sync_mutex()
}

async fn run_with_webdav_settings<T, Fut>(
    operation: impl FnOnce(WebDavSyncSettings) -> Fut,
) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, String>>,
{
    run_with_sync_lock(async { operation(require_enabled_webdav_settings()?).await }).await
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
pub async fn webdav_test_connection(
    settings: WebDavSyncSettings,
    #[allow(non_snake_case)] preserveEmptyPassword: Option<bool>,
) -> Result<Value, String> {
    run_with_sync_lock(async {
        let preserve_empty = preserveEmptyPassword.unwrap_or(true);
        let resolved = resolve_password_for_request(
            settings,
            settings::get_webdav_sync_settings(),
            preserve_empty,
        );
        webdav_sync_service::check_connection(&resolved)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "success": true,
            "message": "WebDAV connection ok"
        }))
    })
    .await
}

#[tauri::command]
pub async fn webdav_sync_upload(state: State<'_, AppState>) -> Result<Value, String> {
    let db = state.db.clone();
    run_with_webdav_settings(|mut settings| async move {
        let result = webdav_sync_service::upload(&db, &mut settings).await;
        map_sync_result(result, |error| {
            persist_sync_error(&mut settings, error, "manual")
        })
    })
    .await
}

#[tauri::command]
pub async fn webdav_sync_download(
    app: AppHandle,
    state: State<'_, AppState>,
    manifest_revision: String,
) -> Result<Value, String> {
    let state = state.inner().clone();
    let (result, post_sync) = run_with_webdav_settings(|mut settings| async move {
        let result = webdav_sync_service::download(&state, &mut settings, &manifest_revision).await;
        let restored = map_sync_result(result, |error| {
            persist_sync_error(&mut settings, error, "manual")
        })?;
        if let Err(error) =
            tauri::async_runtime::spawn_blocking(move || crate::tray::refresh_tray_menu(&app)).await
        {
            log::warn!("[WebDAV] failed to run the tray refresh: {error}");
        }
        Ok(restored)
    })
    .await?;

    // Post-download sync is best-effort: snapshot restore has already succeeded.
    let warning = post_sync_warning_from_result(Ok(post_sync));
    if let Some(msg) = warning.as_ref() {
        log::warn!("[WebDAV] post-download sync warning: {msg}");
    }
    Ok(attach_warning(result, warning))
}

#[tauri::command]
pub async fn webdav_sync_save_settings(
    settings: WebDavSyncSettings,
    #[allow(non_snake_case)] passwordTouched: Option<bool>,
) -> Result<Value, String> {
    run_with_sync_lock(async {
        let resolved = save_sync_settings(settings, passwordTouched.unwrap_or(false))
            .map_err(|e| e.to_string())?;
        let connection_error = webdav_sync_service::check_connection(&resolved)
            .await
            .err()
            .map(|error| error.to_string());
        Ok(json!({ "success": true, "connectionError": connection_error }))
    })
    .await
}

fn save_sync_settings(
    settings: WebDavSyncSettings,
    password_touched: bool,
) -> Result<WebDavSyncSettings, AppError> {
    settings::try_mutate_settings(|current| {
        let existing = current.webdav_sync.clone();
        let mut resolved =
            resolve_password_for_request(settings, existing.clone(), !password_touched);
        resolved.status = existing.map(|settings| settings.status).unwrap_or_default();
        resolved.normalize();
        resolved.validate()?;

        if resolved.enabled {
            if let Some(peer) = current.s3_sync.as_mut() {
                peer.enabled = false;
                peer.auto_sync = false;
            }
        }
        current.webdav_sync = Some(resolved.clone());
        Ok(resolved)
    })
}

#[tauri::command]
pub async fn webdav_sync_fetch_remote_info() -> Result<Value, String> {
    run_with_webdav_settings(|settings| async move {
        let info = webdav_sync_service::fetch_remote_info(&settings)
            .await
            .map_err(|e| e.to_string())?;
        Ok(info.unwrap_or(json!({ "empty": true })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        map_sync_result, persist_sync_error, require_enabled_webdav_settings,
        resolve_password_for_request, run_with_webdav_settings, save_sync_settings,
        webdav_sync_disabled_error, webdav_sync_mutex,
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
    async fn webdav_sync_mutex_is_singleton() {
        let a = webdav_sync_mutex() as *const _;
        let b = webdav_sync_mutex() as *const _;
        assert_eq!(a, b);
    }

    #[tokio::test]
    #[serial]
    async fn webdav_sync_mutex_serializes_concurrent_access() {
        let guard = webdav_sync_mutex().lock().await;
        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_bg = Arc::clone(&acquired);

        let waiter = tokio::spawn(async move {
            let _inner_guard = webdav_sync_mutex().lock().await;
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
        settings::set_webdav_sync_settings(Some(WebDavSyncSettings {
            enabled: true,
            base_url: "https://dav.example.com/".to_string(),
            ..WebDavSyncSettings::default()
        }))
        .expect("seed enabled WebDAV settings");

        let mapped = run_with_webdav_settings(|mut settings| async move {
            map_sync_result(
                Err::<(), _>(AppError::Config("boom".to_string())),
                |error| {
                    assert!(webdav_sync_mutex().try_lock().is_err());
                    persist_sync_error(&mut settings, error, "manual");
                },
            )
        })
        .await;

        assert!(mapped.is_err());
        let saved = settings::get_webdav_sync_settings().expect("load WebDAV settings");
        assert_eq!(saved.status.last_error_source.as_deref(), Some("manual"));
    }

    #[tokio::test]
    #[serial]
    async fn queued_operation_rejects_webdav_disabled_while_waiting() {
        let _home = TestHomeGuard::new();
        let draft = WebDavSyncSettings {
            enabled: true,
            base_url: "https://dav.example.com".to_string(),
            username: "fixture-user".to_string(),
            password: "fixture-password".to_string(),
            ..WebDavSyncSettings::default()
        };
        let guard = webdav_sync_mutex().lock().await;
        save_sync_settings(draft.clone(), true).expect("enable WebDAV");

        let mut queued = Box::pin(run_with_webdav_settings(|_| async { Ok(()) }));
        assert!(futures::poll!(queued.as_mut()).is_pending());

        save_sync_settings(
            WebDavSyncSettings {
                enabled: false,
                ..draft
            },
            true,
        )
        .expect("disable WebDAV");
        drop(guard);

        assert_eq!(queued.await, Err(webdav_sync_disabled_error()));
    }

    #[test]
    fn resolve_password_for_request_preserves_existing_when_requested() {
        let incoming = WebDavSyncSettings {
            base_url: "https://dav.example.com".to_string(),
            username: "alice".to_string(),
            password: String::new(),
            ..WebDavSyncSettings::default()
        };
        let existing = Some(WebDavSyncSettings {
            password: "secret".to_string(),
            ..WebDavSyncSettings::default()
        });
        let resolved = resolve_password_for_request(incoming, existing, true);
        assert_eq!(resolved.password, "secret");
    }

    #[test]
    fn resolve_password_for_request_allows_explicit_empty_password() {
        let incoming = WebDavSyncSettings {
            base_url: "https://dav.example.com".to_string(),
            username: "alice".to_string(),
            password: String::new(),
            ..WebDavSyncSettings::default()
        };
        let existing = Some(WebDavSyncSettings {
            password: "secret".to_string(),
            ..WebDavSyncSettings::default()
        });
        let resolved = resolve_password_for_request(incoming, existing, false);
        assert!(resolved.password.is_empty());
    }

    #[test]
    #[serial]
    fn saving_webdav_switches_from_s3_and_honors_explicit_password_changes() {
        let _home = crate::config::TestHomeGuard::new();
        let draft = WebDavSyncSettings {
            enabled: true,
            base_url: "https://dav.example.com/".to_string(),
            username: "alice".to_string(),
            ..WebDavSyncSettings::default()
        };
        settings::update_settings(AppSettings {
            webdav_sync: Some(WebDavSyncSettings {
                enabled: false,
                password: "fixture-old-password".to_string(),
                status: WebDavSyncStatus {
                    last_sync_at: Some(10),
                    ..Default::default()
                },
                ..draft.clone()
            }),
            s3_sync: Some(S3SyncSettings {
                enabled: true,
                auto_sync: true,
                bucket: "example-bucket".to_string(),
                secret_access_key: "fixture-s3-credential".to_string(),
                status: WebDavSyncStatus {
                    last_sync_at: Some(20),
                    ..Default::default()
                },
                ..S3SyncSettings::default()
            }),
            ..AppSettings::default()
        })
        .expect("seed both transport configurations");

        let resolved = save_sync_settings(
            WebDavSyncSettings {
                password: "fixture-new-password".to_string(),
                ..draft.clone()
            },
            true,
        )
        .expect("switch to WebDAV");
        assert_eq!(resolved.password, "fixture-new-password");
        assert_eq!(resolved.status.last_sync_at, Some(10));
        settings::reload_settings().expect("reload settings after switch");
        let webdav = settings::get_webdav_sync_settings().unwrap();
        let s3 = settings::get_s3_sync_settings().unwrap();
        assert!(webdav.enabled);
        assert!(!s3.enabled);
        assert!(!s3.auto_sync);
        assert_eq!(s3.bucket, "example-bucket");
        assert_eq!(s3.secret_access_key, "fixture-s3-credential");
        assert_eq!(s3.status.last_sync_at, Some(20));

        let resolved = save_sync_settings(draft, true).expect("clear WebDAV password");
        assert!(resolved.password.is_empty());
        assert!(settings::get_webdav_sync_settings()
            .unwrap()
            .password
            .is_empty());
    }

    #[test]
    #[serial]
    fn persist_sync_error_updates_status_without_overwriting_credentials() {
        let _home = TestHomeGuard::new();
        let mut current = WebDavSyncSettings {
            enabled: true,
            base_url: "https://dav.example.com/dav/".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            remote_root: "cc-switch-sync".to_string(),
            profile: "default".to_string(),
            ..WebDavSyncSettings::default()
        };
        crate::settings::set_webdav_sync_settings(Some(current.clone()))
            .expect("seed webdav settings");

        persist_sync_error(
            &mut current,
            &crate::error::AppError::Config("boom".to_string()),
            "manual",
        );

        let after = crate::settings::get_webdav_sync_settings().expect("read webdav settings");
        assert_eq!(after.base_url, "https://dav.example.com/dav/");
        assert_eq!(after.username, "alice");
        assert_eq!(after.password, "secret");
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
    fn require_enabled_webdav_settings_rejects_disabled_config() {
        let _home = TestHomeGuard::new();
        crate::settings::set_webdav_sync_settings(Some(WebDavSyncSettings {
            enabled: false,
            base_url: "https://dav.example.com/dav/".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            ..WebDavSyncSettings::default()
        }))
        .expect("seed disabled webdav settings");

        let err = require_enabled_webdav_settings().expect_err("disabled settings should fail");
        assert!(
            err.contains("disabled") || err.contains("未启用"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[serial]
    fn require_enabled_webdav_settings_returns_settings_when_enabled() {
        let _home = TestHomeGuard::new();
        crate::settings::set_webdav_sync_settings(Some(WebDavSyncSettings {
            enabled: true,
            base_url: "https://dav.example.com/dav/".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            ..WebDavSyncSettings::default()
        }))
        .expect("seed enabled webdav settings");

        let settings =
            require_enabled_webdav_settings().expect("enabled settings should be accepted");
        assert!(settings.enabled);
        assert_eq!(settings.base_url, "https://dav.example.com/dav/");
    }
}
