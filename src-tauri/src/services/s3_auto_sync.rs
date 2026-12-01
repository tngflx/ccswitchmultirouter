use serde_json::json;
use tauri::{AppHandle, Emitter};

use crate::error::AppError;
use crate::services::s3_sync;
use crate::settings::{self, S3SyncSettings};

fn should_run_auto_sync(settings: Option<&S3SyncSettings>) -> bool {
    let Some(sync) = settings else {
        return false;
    };
    sync.enabled && sync.auto_sync
}

fn persist_auto_sync_error(settings: &mut S3SyncSettings, error: &AppError) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some("auto".to_string());
    let _ = settings::update_s3_sync_status(settings.status.clone());
}

fn emit_auto_sync_status_updated(app: &AppHandle, status: &str, error: Option<&str>) {
    let payload = match error {
        Some(message) => json!({
            "source": "auto",
            "status": status,
            "error": message,
        }),
        None => json!({
            "source": "auto",
            "status": status,
        }),
    };

    if let Err(err) = app.emit("s3-sync-status-updated", payload) {
        log::debug!("[S3] failed to emit sync status update event: {err}");
    }
}

pub(crate) async fn try_upload(
    db: &crate::database::Database,
    app: &AppHandle,
) -> Result<bool, AppError> {
    let Some(mut sync_settings) =
        settings::get_s3_sync_settings().filter(|settings| should_run_auto_sync(Some(settings)))
    else {
        return Ok(false);
    };

    match s3_sync::upload_automatically(db, &mut sync_settings).await {
        Ok(true) => emit_auto_sync_status_updated(app, "success", None),
        Ok(false) => {}
        Err(error) => {
            persist_auto_sync_error(&mut sync_settings, &error);
            emit_auto_sync_status_updated(app, "error", Some(&error.to_string()));
            return Err(error);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::should_run_auto_sync;
    use crate::settings::S3SyncSettings;

    #[test]
    fn should_run_auto_sync_requires_enabled_and_auto_sync_flag() {
        assert!(!should_run_auto_sync(None));

        let disabled = S3SyncSettings {
            enabled: false,
            auto_sync: true,
            ..S3SyncSettings::default()
        };
        assert!(!should_run_auto_sync(Some(&disabled)));

        let auto_sync_off = S3SyncSettings {
            enabled: true,
            auto_sync: false,
            ..S3SyncSettings::default()
        };
        assert!(!should_run_auto_sync(Some(&auto_sync_off)));

        let enabled = S3SyncSettings {
            enabled: true,
            auto_sync: true,
            ..S3SyncSettings::default()
        };
        assert!(should_run_auto_sync(Some(&enabled)));
    }

    #[test]
    fn service_layer_does_not_depend_on_commands_layer() {
        let source = include_str!("s3_auto_sync.rs");
        let needle = ["crate", "commands", ""].join("::");
        assert!(
            !source.contains(&needle),
            "services layer should not depend on commands layer"
        );
    }
}
