//! Read-only Codex config diagnostics for Cockpit.

mod native;
mod upstream;

use crate::codex_config::{
    self, CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME, CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID,
    MAX_CODEX_CATALOG_BYTES,
};
use crate::file_revision::FileRevision;
use crate::proxy::providers::codex_reasoning::CodexReasoningEffort;
use serde::Serialize;
use std::future::Future;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Manager, State};
use tokio::sync::Mutex as AsyncMutex;
use toml_edit::{DocumentMut, Item};

const STARTUP_DELAY: Duration = Duration::from_secs(15);
const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Passed,
    Warning,
    Failed,
    Unavailable,
    NotConfigured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Finding {
    status: CheckStatus,
    reason: Option<&'static str>,
}

impl Finding {
    const fn new(status: CheckStatus, reason: &'static str) -> Self {
        Self {
            status,
            reason: Some(reason),
        }
    }

    const PASSED: Self = Self {
        status: CheckStatus::Passed,
        reason: None,
    };

    const NOT_CONFIGURED: Self = Self {
        status: CheckStatus::NotConfigured,
        reason: None,
    };
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct LocalChecks {
    config: Finding,
    catalog: Finding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeKind {
    Cli,
    Desktop,
}

#[derive(Clone, Debug, Serialize)]
struct RuntimeCheck {
    kind: RuntimeKind,
    version: Option<String>,
    status: CheckStatus,
    reason: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SchemaChannel {
    Stable,
    Prerelease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SchemaStatus {
    Unchanged,
    Changed,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SchemaCheck {
    channel: SchemaChannel,
    reviewed_version: String,
    version: Option<String>,
    status: SchemaStatus,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexCompatibilityStatus {
    checking: bool,
    checked_at: Option<String>,
    local: Option<LocalChecks>,
    runtimes: Vec<RuntimeCheck>,
    schemas: Vec<SchemaCheck>,
}

#[derive(Default)]
pub(crate) struct CodexCompatibilityMonitor {
    latest: Mutex<CodexCompatibilityStatus>,
    in_flight: AsyncMutex<()>,
}

impl CodexCompatibilityMonitor {
    fn latest(&self) -> std::sync::MutexGuard<'_, CodexCompatibilityStatus> {
        self.latest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn status(&self) -> CodexCompatibilityStatus {
        let mut status = self.latest().clone();
        status.checking = self.in_flight.try_lock().is_err();
        status
    }

    async fn refresh(
        &self,
        collect: impl Future<Output = CodexCompatibilityStatus>,
        manual: bool,
    ) -> CodexCompatibilityStatus {
        let check = match self.in_flight.try_lock() {
            Ok(check) => check,
            Err(_) => {
                // Wait for the check already in progress. A manual "Check now"
                // must not return evidence that started before the click.
                drop(self.in_flight.lock().await);
                if !manual {
                    return self.status();
                }
                let check = self.in_flight.lock().await;
                let status = collect.await;
                *self.latest() = status.clone();
                drop(check);
                return status;
            }
        };
        let status = collect.await;
        *self.latest() = status.clone();
        drop(check);
        status
    }
}

pub(crate) fn start_periodic_checks(app: &tauri::AppHandle) {
    let monitor = Arc::new(CodexCompatibilityMonitor::default());
    if !app.manage(monitor.clone()) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(STARTUP_DELAY).await;
        loop {
            monitor.refresh(collect(), false).await;
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

#[tauri::command]
pub(crate) fn get_codex_compatibility_status(
    monitor: State<'_, Arc<CodexCompatibilityMonitor>>,
) -> CodexCompatibilityStatus {
    monitor.status()
}

#[tauri::command]
pub(crate) async fn check_codex_compatibility(
    monitor: State<'_, Arc<CodexCompatibilityMonitor>>,
) -> Result<CodexCompatibilityStatus, String> {
    Ok(monitor.refresh(collect(), true).await)
}

async fn collect() -> CodexCompatibilityStatus {
    let (local, (runtimes, schemas)) = tokio::join!(
        async {
            tokio::task::spawn_blocking(|| inspect_local(&codex_config::get_codex_config_dir()))
                .await
                .unwrap_or_else(|_| local_unavailable("local_read_unavailable"))
        },
        async { tokio::join!(check_runtimes(), upstream::check()) },
    );
    CodexCompatibilityStatus {
        checking: false,
        checked_at: Some(chrono::Utc::now().to_rfc3339()),
        local: Some(local),
        runtimes,
        schemas,
    }
}

async fn check_runtimes() -> Vec<RuntimeCheck> {
    let Ok((cli, desktop)) =
        tokio::task::spawn_blocking(codex_config::codex_compatibility_executables).await
    else {
        return [RuntimeKind::Cli, RuntimeKind::Desktop]
            .into_iter()
            .map(|kind| RuntimeCheck {
                kind,
                version: None,
                status: CheckStatus::Unavailable,
                reason: Some("probe_unavailable"),
            })
            .collect();
    };
    let (cli, desktop) = tokio::join!(
        native::probe(RuntimeKind::Cli, cli),
        native::probe(RuntimeKind::Desktop, desktop),
    );
    vec![cli, desktop]
}

fn local_unavailable(reason: &'static str) -> LocalChecks {
    let unavailable = Finding::new(CheckStatus::Unavailable, reason);
    LocalChecks {
        config: unavailable,
        catalog: unavailable,
    }
}

fn read_text(path: &Path, limit: u64) -> io::Result<(String, Option<FileRevision>)> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file limit"));
    }
    let file = std::fs::File::open(path)?;
    let revision = FileRevision::from_file(&file);
    let mut content = String::new();
    file.take(limit + 1).read_to_string(&mut content)?;
    if content.len() as u64 > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file limit"));
    }
    Ok((content, revision))
}

fn inspect_local(directory: &Path) -> LocalChecks {
    let path = directory.join("config.toml");
    let (text, revision) = match read_text(&path, MAX_CONFIG_BYTES) {
        Ok(snapshot) => snapshot,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return LocalChecks {
                config: Finding::NOT_CONFIGURED,
                catalog: Finding::NOT_CONFIGURED,
            };
        }
        Err(_) => return local_unavailable("local_read_unavailable"),
    };
    if revision.is_none() || revision != FileRevision::read(&path) {
        return local_unavailable("config_changed_during_check");
    }
    let Ok(config) = text.parse::<DocumentMut>() else {
        return LocalChecks {
            config: Finding::new(CheckStatus::Failed, "invalid_toml"),
            catalog: Finding::new(CheckStatus::Unavailable, "invalid_toml"),
        };
    };
    let checks = LocalChecks {
        config: inspect_config(&config),
        catalog: inspect_catalog(directory, &config, &text),
    };
    if revision != FileRevision::read(&path) {
        return local_unavailable("config_changed_during_check");
    }
    checks
}

fn inspect_config(config: &DocumentMut) -> Finding {
    use CheckStatus::{Failed, Warning};
    let provider = config.get("model_provider");
    let provider_id = provider.and_then(Item::as_str);
    let providers = config.get("model_providers");
    if (provider.is_some() && provider_id.is_none_or(|id| id.trim().is_empty()))
        || providers.is_some_and(|item| item.as_table_like().is_none())
    {
        return Finding::new(Failed, "invalid_provider");
    }
    if provider_id == Some(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
        && providers
            .and_then(Item::as_table_like)
            .and_then(|table| table.get(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID))
            .is_none()
    {
        return Finding::new(Failed, "invalid_provider");
    }
    if let Some(table) = providers.and_then(Item::as_table_like) {
        for (id, item) in table.iter() {
            let Some(provider) = item.as_table_like() else {
                return Finding::new(Failed, "invalid_provider");
            };
            if codex_config::is_stale_codex_builtin_provider_override(id, item) {
                return Finding::new(Failed, "reserved_provider_override");
            }
            if provider
                .get("wire_api")
                .is_some_and(|wire| wire.as_str() != Some("responses"))
            {
                return Finding::new(Failed, "unsupported_wire_api");
            }
        }
    }
    if config.get("disable_response_storage").is_some() {
        return Finding::new(Warning, "retired_storage_key");
    }
    Finding::PASSED
}

fn inspect_catalog(directory: &Path, config: &DocumentMut, text: &str) -> Finding {
    use CheckStatus::{Failed, Unavailable};
    let intentionally_empty =
        codex_config::codex_empty_catalog_revision_from_config(text).is_some();
    let pointer = config.get("model_catalog_json");
    let pointer_path = pointer
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Path::new);
    if pointer.is_some() && (pointer_path.is_none() || intentionally_empty) {
        return Finding::new(Failed, "invalid_catalog_pointer");
    }
    let path = if intentionally_empty {
        directory.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
    } else if let Some(path) = pointer_path {
        if path.file_name().and_then(|name| name.to_str())
            != Some(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        {
            return Finding::new(Unavailable, "external_catalog");
        }
        let Some(path) =
            codex_config::resolve_cc_switch_catalog_path_in_document(config, directory)
        else {
            return Finding::new(Failed, "invalid_catalog_pointer");
        };
        path
    } else {
        return Finding::NOT_CONFIGURED;
    };
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Finding::new(Failed, "catalog_missing");
        }
        Err(_) => return Finding::new(Unavailable, "local_read_unavailable"),
    };
    let Ok(root) = directory.canonicalize() else {
        return Finding::new(Unavailable, "local_read_unavailable");
    };
    if !crate::config::path_is_within(&root, &path) {
        return Finding::new(Failed, "invalid_catalog_pointer");
    }
    let (content, revision) = match read_text(&path, MAX_CODEX_CATALOG_BYTES) {
        Ok(snapshot) => snapshot,
        Err(_) => return Finding::new(Unavailable, "local_read_unavailable"),
    };
    if revision.is_none() || revision != FileRevision::read(&path) {
        return Finding::new(Unavailable, "config_changed_during_check");
    }
    let Ok(catalog) = serde_json::from_str::<serde_json::Value>(&content) else {
        return Finding::new(Failed, "catalog_invalid");
    };
    inspect_catalog_shape(&catalog, config, text, intentionally_empty)
}

fn inspect_catalog_shape(
    catalog: &serde_json::Value,
    config: &DocumentMut,
    text: &str,
    intentionally_empty: bool,
) -> Finding {
    use CheckStatus::Failed;
    let Some(rows) = catalog.get("models").and_then(serde_json::Value::as_array) else {
        return Finding::new(Failed, "catalog_invalid");
    };
    // A deliberately empty projection omits the native pointer. Current
    // Codex requires a non-empty models array when the pointer is present.
    if rows.is_empty() != intentionally_empty
        || rows.iter().any(|model| {
            model
                .get("slug")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
        })
    {
        return Finding::new(Failed, "catalog_invalid");
    }
    if rows.iter().any(|model| {
        !model
            .get("supported_reasoning_levels")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|levels| {
                levels.iter().all(|level| {
                    level
                        .get("effort")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|effort| effort.parse::<CodexReasoningEffort>().is_ok())
                        && level
                            .get("description")
                            .is_some_and(serde_json::Value::is_string)
                })
            })
    }) {
        return Finding::new(Failed, "invalid_reasoning_levels");
    }
    let revision = codex_config::codex_model_catalog_revision_from_config(text);
    let provider = config.get("model_provider").and_then(Item::as_str);
    if !codex_config::codex_model_catalog_matches_live_snapshot(
        catalog,
        provider,
        revision.as_deref(),
        true,
    ) {
        return Finding::new(Failed, "catalog_revision_mismatch");
    }
    Finding::PASSED
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROUTER: &str = r#"
model_provider = "codex_model_router_v2"
model_catalog_json = "cc-switch-model-catalog.json"
[history]
persistence = "none"
[desktop]
composerPlainTextMode = true
[model_providers.codex_model_router_v2]
wire_api = "responses"
"#;

    #[test]
    fn codex_compatibility_local_monitor_catches_the_historical_catalog_failure() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        assert_eq!(inspect_local(dir).config.status, CheckStatus::NotConfigured);
        let config = dir.join("config.toml");
        let catalog = dir.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
        std::fs::write(&config, ROUTER).unwrap();
        assert_eq!(inspect_local(dir).catalog.reason, Some("catalog_missing"));
        std::fs::write(&catalog, r#"{"models":[{"slug":"fixture"}]}"#).unwrap();
        let status = inspect_local(dir);
        assert_eq!(status.config, Finding::PASSED);
        assert_eq!(status.catalog.reason, Some("invalid_reasoning_levels"));
        std::fs::write(
            &catalog,
            r#"{"models":[{"slug":"fixture","supported_reasoning_levels":[]}]}"#,
        )
        .unwrap();
        assert_eq!(inspect_local(dir).catalog, Finding::PASSED);
    }

    #[test]
    fn codex_compatibility_does_not_mark_external_catalogs_or_invalid_native_toml_healthy() {
        let scratch = tempfile::tempdir().unwrap();
        let config = scratch.path().join("config.toml");
        std::fs::write(&config, r#"model_catalog_json = "user-models.json""#).unwrap();
        let status = inspect_local(scratch.path());
        assert_eq!(status.config, Finding::PASSED);
        assert_eq!(
            status.catalog,
            Finding::new(CheckStatus::Unavailable, "external_catalog")
        );
        std::fs::write(&config, "model = [").unwrap();
        let status = inspect_local(scratch.path());
        assert_eq!(status.config.status, CheckStatus::Failed);
        assert_eq!(status.catalog.status, CheckStatus::Unavailable);
    }

    #[test]
    fn codex_compatibility_labels_known_config_conflicts_without_values() {
        let config: DocumentMut = ROUTER
            .replace("wire_api = \"responses\"", "wire_api = \"chat\"")
            .parse()
            .unwrap();
        let finding = inspect_config(&config);
        assert_eq!(
            serde_json::to_value(finding).unwrap(),
            json!({"status":"failed","reason":"unsupported_wire_api"})
        );
        let config: DocumentMut = format!("disable_response_storage = true\n{ROUTER}")
            .parse()
            .unwrap();
        assert_eq!(
            inspect_config(&config),
            Finding::new(CheckStatus::Warning, "retired_storage_key")
        );
    }

    #[test]
    fn codex_compatibility_distinguishes_stale_provider_overrides_from_native_overlays() {
        let stale = r#"[model_providers.openai]
base_url = "https://example.invalid/v1"
wire_api = "responses"
"#;
        let overlay = r#"[model_providers.openai]
model_catalog_url = "https://example.invalid/models"
"#;
        assert_eq!(
            inspect_config(&stale.parse().unwrap()).reason,
            Some("reserved_provider_override")
        );
        assert_eq!(inspect_config(&overlay.parse().unwrap()), Finding::PASSED);
    }

    #[test]
    fn codex_compatibility_checks_catalog_entries_and_revision_binding() {
        let config = ROUTER.parse().unwrap();
        let mut catalog = json!({"models": [{
            "slug": "fixture",
            "supported_reasoning_levels": ["medium"]
        }]});
        assert_eq!(
            inspect_catalog_shape(&catalog, &config, ROUTER, false).reason,
            Some("invalid_reasoning_levels")
        );
        catalog["models"][0]["supported_reasoning_levels"] =
            json!([{"effort": "medium", "description": "Medium"}]);
        assert_eq!(
            inspect_catalog_shape(&catalog, &config, ROUTER, false),
            Finding::PASSED
        );
        catalog["ccSwitchModelProvider"] = json!("old-router");
        assert_eq!(
            inspect_catalog_shape(&catalog, &config, ROUTER, false).reason,
            Some("catalog_revision_mismatch")
        );
    }

    #[tokio::test]
    async fn periodic_checks_share_one_result_but_manual_checks_refresh_after_it() {
        let monitor = CodexCompatibilityMonitor::default();
        let (finish, pending) = tokio::sync::oneshot::channel();
        let mut periodic = std::pin::pin!(monitor.refresh(
            async {
                pending.await.unwrap();
                CodexCompatibilityStatus {
                    checked_at: Some("periodic-check".into()),
                    ..Default::default()
                }
            },
            false,
        ));
        assert!(futures::poll!(periodic.as_mut()).is_pending());
        assert!(monitor.status().checking);
        let mut joined_periodic = std::pin::pin!(monitor.refresh(
            async { panic!("a periodic check must join the in-flight result") },
            false,
        ));
        assert!(futures::poll!(joined_periodic.as_mut()).is_pending());
        let mut manual = std::pin::pin!(monitor.refresh(
            async {
                CodexCompatibilityStatus {
                    checked_at: Some("manual-check".into()),
                    ..Default::default()
                }
            },
            true,
        ));
        assert!(futures::poll!(manual.as_mut()).is_pending());
        finish.send(()).unwrap();
        assert_eq!(periodic.await.checked_at.as_deref(), Some("periodic-check"));
        assert_eq!(
            joined_periodic.await.checked_at.as_deref(),
            Some("periodic-check")
        );
        assert_eq!(manual.await.checked_at.as_deref(), Some("manual-check"));
        assert_eq!(monitor.status().checked_at.as_deref(), Some("manual-check"));
        assert!(!monitor.status().checking);
    }
}
