use crate::codex_multirouter::projection::{
    active_codex_multirouter_v2_id, ensure_codex_multirouter_projection,
    CodexRoutingProjectionStatus,
};
use crate::database::Database;
use crate::error::AppError;
use crate::orchestration::{Run, Settings};
use crate::store::AppState;
use serde::Serialize;
use tauri::{AppHandle, State};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationSaveResult {
    settings: Settings,
    codex_projection: Option<CodexRoutingProjectionStatus>,
    publication_error: Option<String>,
}

#[tauri::command]
pub async fn get_orchestration_settings(app: AppHandle) -> Result<Settings, String> {
    super::run_app_state_blocking(&app, |state| {
        state
            .db
            .get_orchestration_settings()
            .map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn save_orchestration_settings(
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<OrchestrationSaveResult, String> {
    super::run_codex_projection_command(state.inner(), move |state| {
        save_settings_and_publish(&state.db, settings).map_err(|error| error.to_string())
    })
    .await
}

fn save_settings_and_publish(
    db: &Database,
    settings: Settings,
) -> Result<OrchestrationSaveResult, AppError> {
    settings.validate_providers(db)?;
    db.save_orchestration_settings(&settings)?;
    let publication = active_codex_multirouter_v2_id(db).and_then(|router_id| {
        router_id
            .map(|router_id| ensure_codex_multirouter_projection(db, &router_id, true))
            .transpose()
    });
    Ok(save_result(settings, publication))
}

fn save_result(
    settings: Settings,
    publication: Result<Option<CodexRoutingProjectionStatus>, AppError>,
) -> OrchestrationSaveResult {
    match publication {
        Ok(codex_projection) => OrchestrationSaveResult {
            settings,
            codex_projection,
            publication_error: None,
        },
        // Projection errors can contain upstream configuration. Only return a safe diagnostic.
        Err(_) => OrchestrationSaveResult {
            settings,
            codex_projection: None,
            publication_error: Some("projection_publish_failed".into()),
        },
    }
}

#[tauri::command]
pub fn list_orchestration_runs(state: State<'_, AppState>) -> Result<Vec<Run>, String> {
    state
        .db
        .list_orchestration_runs()
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn cancel_orchestration_run(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<bool, String> {
    if run_id.trim().is_empty() {
        return Err("run_id is required".into());
    }
    let Some(mut run) = state
        .db
        .get_orchestration_run(&run_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    if run.finished_at.is_some() || run.status != "running" {
        return Ok(false);
    }
    let requested = crate::proxy::orchestration_runtime::request_cancel(&run_id);
    if requested {
        run.status = "cancellation_requested".to_string();
        state
            .db
            .save_orchestration_run(&run)
            .map_err(|error| error.to_string())?;
    }
    Ok(requested)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn orchestration_settings_read_uses_async_dispatch() {
        fn assert_async_command<F>(_: impl FnOnce(AppHandle) -> F)
        where
            F: Future<Output = Result<Settings, String>> + Send,
        {
        }

        assert_async_command(get_orchestration_settings);
    }

    #[test]
    fn publication_failure_preserves_saved_settings_and_redacts_details() {
        let result = save_result(
            crate::orchestration::fixture(),
            Err(crate::error::AppError::Message(
                "sensitive diagnostic".into(),
            )),
        );
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["settings"]["profiles"][0]["id"], "test");
        assert_eq!(value["publicationError"], "projection_publish_failed");
        assert!(!value.to_string().contains("sensitive diagnostic"));
        assert!(result.codex_projection.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn orchestration_save_compiles_active_projection_once() {
        use crate::codex_multirouter::compiler::router_compilation_count;
        use crate::provider::{Provider, ProviderMeta};
        use serde_json::json;

        let _home = crate::config::TestHomeGuard::new();
        let db = Database::memory().expect("open test database");
        let mut target = Provider::with_id(
            "target".into(),
            "Target".into(),
            json!({
                "base_url": "https://target.example/v1",
                "modelCatalog": {"models": [{"model": "example-model"}]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".into()),
            ..Default::default()
        });
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "defaultRouteId": "target",
                    "routes": [{
                        "id": "target",
                        "enabled": true,
                        "targetProviderId": "target",
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &target).expect("save target");
        db.save_provider("codex", &router).expect("save router");
        db.set_current_provider("codex", &router.id)
            .expect("activate router");

        let mut settings = crate::orchestration::fixture();
        settings.enabled = false;
        let before = router_compilation_count();
        let result = save_settings_and_publish(&db, settings).expect("save settings");
        assert_eq!(router_compilation_count() - before, 1);
        assert_eq!(
            result
                .codex_projection
                .expect("projection result")
                .router_provider_id,
            router.id
        );
        assert_eq!(
            db.get_orchestration_settings().unwrap().profiles[0].id,
            "test"
        );
    }
}
