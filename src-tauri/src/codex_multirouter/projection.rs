use super::compile_inputs::{routing_inputs_revision, ActivationRoutingInputs};
use super::compiler::{
    compile_v2, compile_v2_strict, supported_router_default_effort, CompiledCodexModel,
    CompiledCodexRoutingPlan,
};
use super::schema::{CodexRouteAuthSource, CodexRoutingConfigV2, CodexRoutingDocument};
use crate::database::{Database, ProviderRevision};
use crate::error::AppError;
use crate::provider::Provider;
use crate::proxy::json_canonical::short_value_hash;
use crate::services::provider::CodexCommonConfigEdit;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

const PROJECTION_SETTING_PREFIX: &str = "codex_multirouter_projection:";
// Bump when generated Sub-Agent governance/role templates change. Existing
// persisted Ready receipts must not suppress regeneration after an app upgrade.
const SUBAGENT_PROJECTION_TEMPLATE_REVISION: u32 = 1;

fn projection_publish_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) fn lock_projection_publication() -> MutexGuard<'static, ()> {
    projection_publish_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(crate) fn assert_projection_publication_locked() {
    assert!(matches!(
        projection_publish_lock().try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
}

pub(crate) fn commit_public_catalog_snapshot<T>(commit: impl FnOnce() -> T) -> T {
    // A projection reads the public snapshot during compilation, publication,
    // and verification. Commit the fetched snapshot outside that sequence.
    let _publish_guard = lock_projection_publication();
    commit()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionState {
    Ready,
    Pending,
    NotRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionCapabilitySources {
    pub context_window: String,
    pub input_modalities: String,
    pub reasoning: String,
    pub codex_cache: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionRouteDiagnostic {
    pub route_id: String,
    pub route_label: Option<String>,
    pub target_provider_id: String,
    pub target_provider_name: String,
    pub visible_model: String,
    pub canonical_model: String,
    pub upstream_model: String,
    pub api_format: String,
    pub api_format_source: String,
    pub auth_owner: String,
    pub capability_sources: ProjectionCapabilitySources,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiRouterModelCatalog {
    pub router_provider_id: String,
    pub model_catalog: Value,
    pub source_model_order: Vec<String>,
    pub routes: Vec<ProjectionRouteDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexRoutingProjectionStatus {
    pub schema_version: u32,
    pub router_provider_id: String,
    pub state: ProjectionState,
    pub dependency_fingerprint: String,
    pub generated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<ProjectionRouteDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CodexRoutingProjectionArtifact {
    pub router_provider_id: String,
    pub dependency_fingerprint: String,
    pub projection_settings: Value,
    pub compiled: CompiledCodexRoutingPlan,
    // Private, ephemeral provenance receipt for the aliases derived from the
    // validated orchestration snapshot. Public projection JSON is mutable for
    // live config merging, but cannot grant additional model capabilities.
    orchestration_models: Vec<Value>,
    // Current Common Config ownership is derived from the DB source, never
    // inferred from merged TOML or persisted as a competing Router setting.
    common_reasoning_effort: Option<crate::proxy::providers::codex_reasoning::CodexReasoningEffort>,
}

impl CodexRoutingProjectionArtifact {
    pub(crate) fn orchestration_models(&self) -> &[Value] {
        &self.orchestration_models
    }

    pub(crate) fn common_reasoning_effort(
        &self,
    ) -> Option<crate::proxy::providers::codex_reasoning::CodexReasoningEffort> {
        self.common_reasoning_effort
    }
}

pub(crate) struct ActivationProjection {
    pub(crate) artifact: CodexRoutingProjectionArtifact,
    inputs: Option<(ProviderRevision, ActivationRoutingInputs)>,
    orchestration: crate::orchestration::Settings,
}

impl ActivationProjection {
    pub(crate) fn build(db: &Database, router_provider_id: &str) -> Result<Self, AppError> {
        let inputs = db
            .provider_revision()
            .ok()
            .zip(ActivationRoutingInputs::read());
        let (artifact, orchestration) =
            build_projection_artifact_with_orchestration(db, router_provider_id)?;
        let inputs = inputs.filter(|(provider, routing)| {
            routing_inputs_revision().as_ref() == Some(&routing.revision)
                && db.provider_revision().ok().as_ref() == Some(provider)
        });
        Ok(Self {
            artifact,
            inputs,
            orchestration,
        })
    }

    pub(crate) fn provider_revision(&self) -> Option<ProviderRevision> {
        self.inputs.as_ref().map(|(revision, _)| *revision)
    }

    pub(crate) fn after_provider_selection(mut self, revision: ProviderRevision) -> Self {
        if let Some((provider_revision, _)) = self.inputs.as_mut() {
            *provider_revision = revision;
        }
        self
    }

    fn matches_current_inputs(&self, db: &Database, router_provider_id: &str) -> Option<bool> {
        let (provider, routing) = self.inputs.as_ref()?;
        if self.artifact.router_provider_id != router_provider_id
            || db.provider_revision().ok().as_ref() != Some(provider)
            || !routing.matches(&ActivationRoutingInputs::read()?)
        {
            return Some(false);
        }
        let router = db.get_provider_by_id(router_provider_id, "codex").ok()??;
        let orchestration = db
            .get_orchestration_settings()
            .ok()?
            .routable_settings(db)
            .ok()?;
        let effort = crate::services::provider::codex_common_reasoning_effort(db, &router).ok()?;
        Some(
            effort == self.artifact.common_reasoning_effort()
                && serde_json::to_value(orchestration).ok()?
                    == serde_json::to_value(&self.orchestration).ok()?
                && db.provider_revision().ok().as_ref() == Some(provider),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionReadBack {
    pub dependency_fingerprint: String,
    pub catalog_verified: bool,
    pub config_verified: bool,
    pub cache_verified: bool,
    pub agent_files_verified: bool,
}

impl ProjectionReadBack {
    pub fn verified(dependency_fingerprint: String) -> Self {
        Self {
            dependency_fingerprint,
            catalog_verified: true,
            config_verified: true,
            cache_verified: true,
            agent_files_verified: true,
        }
    }

    fn agrees_with(&self, expected: &str) -> bool {
        self.dependency_fingerprint == expected
            && self.catalog_verified
            && self.config_verified
            && self.cache_verified
            && self.agent_files_verified
    }
}

pub fn ensure_codex_multirouter_projection(
    db: &Database,
    router_provider_id: &str,
    force: bool,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    ensure_codex_multirouter_projection_with_provider_config(db, router_provider_id, force, None)
}

pub(crate) fn ensure_codex_multirouter_projection_with_provider_config(
    db: &Database,
    router_provider_id: &str,
    force: bool,
    provider_config: Option<&str>,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    ensure_codex_multirouter_projection_with_provider_config_edit(
        db,
        router_provider_id,
        force,
        provider_config,
        None,
    )
}

pub(crate) fn ensure_codex_multirouter_projection_with_provider_config_edit(
    db: &Database,
    router_provider_id: &str,
    force: bool,
    provider_config: Option<&str>,
    common_edit: Option<&CodexCommonConfigEdit>,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    let _publish_guard = lock_projection_publication();
    let provider_revision = db.provider_revision()?;
    require_active_codex_router(db, router_provider_id)?;
    let snapshot = db.read_codex_provider_set_snapshot()?;
    let verify_provider_revision = || {
        if snapshot.revision() != provider_revision || db.provider_revision()? != provider_revision
        {
            return Err(AppError::Conflict(
                "Codex providers changed during MultiRouter projection".to_string(),
            ));
        }
        Ok(())
    };
    let compilation =
        build_projection_artifact_from_providers(db, router_provider_id, &snapshot.providers);
    verify_provider_revision()?;
    let (artifact, _) = compilation?;
    let projection_inputs =
        crate::codex_config::CodexProjectionInputs::new(db, &artifact, &snapshot.providers);
    ensure_compiled_projection(
        db,
        &artifact,
        ProjectionRefresh::for_ensure(force || common_edit.is_some()),
        |_| {
            projection_inputs
                .as_ref()
                .map_err(ToString::to_string)?
                .publish_with_provider_config(provider_config, common_edit)
                .map_err(|error| error.to_string())
        },
        |_| {
            projection_inputs
                .as_ref()
                .map_err(ToString::to_string)?
                .read_back()
                .map_err(|error| error.to_string())
        },
        verify_provider_revision,
    )
}

/// A successful switch already wrote the live projection. Verify it against current
/// dependencies after the active profile points at the new Router and repair any drift.
pub(crate) fn verify_activated_codex_multirouter_projection(
    db: &Database,
    router_provider_id: &str,
    written_projection: Option<&ActivationProjection>,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    ensure_projection_with_refresh(
        db,
        router_provider_id,
        ProjectionRefresh::VerifyActivation(written_projection),
        |artifact| {
            crate::codex_config::publish_codex_multirouter_projection_for_database(db, artifact)
                .map_err(|error| error.to_string())
        },
    )
}

fn require_active_codex_router(db: &Database, router_provider_id: &str) -> Result<(), AppError> {
    if super::active_codex_router_id(db)?.as_deref() != Some(router_provider_id) {
        return Err(AppError::InvalidInput(format!(
            "codex_multirouter_projection_not_active: activate Router {router_provider_id} before publishing its shared live projection"
        )));
    }
    Ok(())
}

pub fn inspect_codex_multirouter_projection(
    db: &Database,
    router_provider_id: &str,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    let providers = db.get_all_providers("codex")?.into_iter().collect();
    let (artifact, _) =
        build_projection_artifact_from_providers(db, router_provider_id, &providers)?;
    if super::active_codex_router_id(db)?.as_deref() != Some(router_provider_id) {
        return Ok(projection_status(
            &artifact,
            ProjectionState::NotRequired,
            Some("projection_inactive"),
            Some("This Router is inactive; its shared live projection will be generated when activated"),
        ));
    }
    match crate::codex_config::read_back_codex_multirouter_projection_with_providers(
        db, &artifact, &providers,
    ) {
        Ok(read_back) if read_back.agrees_with(&artifact.dependency_fingerprint) => Ok(
            projection_status(&artifact, ProjectionState::Ready, None, None),
        ),
        Ok(_) => Ok(projection_status(
            &artifact,
            ProjectionState::Pending,
            Some("projection_live_drift"),
            Some("Codex live catalog, config, cache, or managed Agent files differ from the current Provider-derived projection"),
        )),
        Err(_) => Ok(projection_status(
            &artifact,
            ProjectionState::Pending,
            Some("projection_readback_failed"),
            Some("Codex live projection could not be read back; retry is available"),
        )),
    }
}

pub fn inspect_active_codex_multirouter_projection(
    db: &Database,
) -> Result<Option<CodexRoutingProjectionStatus>, AppError> {
    active_codex_multirouter_v2_id(db)?
        .map(|provider_id| inspect_codex_multirouter_projection(db, &provider_id))
        .transpose()
}

pub(crate) fn active_codex_multirouter_v2_id(db: &Database) -> Result<Option<String>, AppError> {
    let Some(provider_id) = super::active_codex_router_id(db)? else {
        return Ok(None);
    };
    let Some(provider) = db.get_provider_by_id(&provider_id, "codex")? else {
        return Ok(None);
    };
    let is_schema_v2_router = provider
        .settings_config
        .get("codexRouting")
        .and_then(|value| CodexRoutingDocument::parse(value).ok())
        .is_some_and(|document| matches!(document, CodexRoutingDocument::V2(_)));
    Ok(is_schema_v2_router.then_some(provider_id))
}

pub fn ensure_projection_with_publisher<F>(
    db: &Database,
    router_provider_id: &str,
    force: bool,
    publish: F,
) -> Result<CodexRoutingProjectionStatus, AppError>
where
    F: FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
{
    ensure_projection_with_refresh(
        db,
        router_provider_id,
        ProjectionRefresh::for_ensure(force),
        publish,
    )
}

pub(crate) fn ensure_projection_after_official_catalog_refresh(
    db: &Database,
    router_provider_id: &str,
    scope: crate::codex_config::OfficialCatalogRefreshScope,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    let _publish_guard = lock_projection_publication();
    // Resolve ownership and compile against the same SQLite provider revision.
    let provider_revision = db.provider_revision()?;
    require_active_codex_router_for_official_refresh(db, router_provider_id)?;
    let snapshot = db.read_codex_provider_set_snapshot()?;
    let verify_provider_revision = || {
        if snapshot.revision() != provider_revision || db.provider_revision()? != provider_revision
        {
            return Err(AppError::Conflict(
                "Codex providers changed during official catalog refresh".to_string(),
            ));
        }
        Ok(())
    };
    let compilation =
        build_projection_artifact_from_providers(db, router_provider_id, &snapshot.providers);
    verify_provider_revision()?;
    let (artifact, _) = compilation?;
    let projection_inputs =
        crate::codex_config::CodexProjectionInputs::new(db, &artifact, &snapshot.providers);
    ensure_compiled_projection(
        db,
        &artifact,
        ProjectionRefresh::ReuseVerifiedLive,
        |_| {
            projection_inputs
                .as_ref()
                .map_err(ToString::to_string)?
                .publish_after_official_refresh(scope, &verify_provider_revision)
                .map_err(|error| error.to_string())
        },
        |_| {
            projection_inputs
                .as_ref()
                .map_err(ToString::to_string)?
                .read_back()
                .map_err(|error| error.to_string())
        },
        verify_provider_revision,
    )
}

fn require_active_codex_router_for_official_refresh(
    db: &Database,
    router_provider_id: &str,
) -> Result<(), AppError> {
    if super::active_codex_router_id(db)?.as_deref() != Some(router_provider_id) {
        return Err(AppError::Conflict(format!(
            "codex_multirouter_projection_not_active: activate Router {router_provider_id} before publishing its shared live projection"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ProjectionRefresh<'a> {
    ForcePublish,
    ReuseReady,
    ReuseVerifiedLive,
    VerifyActivation(Option<&'a ActivationProjection>),
}

impl ProjectionRefresh<'_> {
    fn for_ensure(force: bool) -> Self {
        if force {
            Self::ForcePublish
        } else {
            Self::ReuseReady
        }
    }
}

fn ensure_projection_with_refresh<F>(
    db: &Database,
    router_provider_id: &str,
    refresh: ProjectionRefresh<'_>,
    publish: F,
) -> Result<CodexRoutingProjectionStatus, AppError>
where
    F: FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
{
    ensure_projection_with_publisher_and_verifier(
        db,
        router_provider_id,
        refresh,
        publish,
        |artifact| {
            crate::codex_config::read_back_codex_multirouter_projection_for_database(db, artifact)
                .map_err(|error| error.to_string())
        },
    )
}

fn ensure_projection_with_publisher_and_verifier<F, V>(
    db: &Database,
    router_provider_id: &str,
    refresh: ProjectionRefresh<'_>,
    publish: F,
    mut verify: V,
) -> Result<CodexRoutingProjectionStatus, AppError>
where
    F: FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
    V: FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
{
    // The catalog/config/cache files are one shared projection. Build, publish,
    // read back and persist status under the same process-wide boundary so an
    // older concurrent rebuild cannot finish after and overwrite newer state.
    let _publish_guard = lock_projection_publication();
    if let ProjectionRefresh::VerifyActivation(written_projection) = refresh {
        require_active_codex_router(db, router_provider_id)?;
        if let Some(written) = written_projection {
            let artifact = &written.artifact;
            if written.matches_current_inputs(db, router_provider_id) == Some(true)
                && verify(artifact)
                    .is_ok_and(|readback| readback.agrees_with(&artifact.dependency_fingerprint))
                && written.matches_current_inputs(db, router_provider_id) == Some(true)
            {
                require_active_codex_router(db, router_provider_id)?;
                let status = projection_status(artifact, ProjectionState::Ready, None, None);
                write_projection_status(db, &status)?;
                return Ok(status);
            }
        }
    }
    // The normal publication callback derives its provider classification from
    // the database again. Keep the artifact and that callback tied to the same
    // provider revision so a concurrent Provider mutation cannot be certified
    // Ready under the older dependency fingerprint.
    let provider_revision = db.provider_revision()?;
    let artifact = build_projection_artifact(db, router_provider_id)?;
    let verify_provider_revision = || {
        if db.provider_revision()? != provider_revision {
            return Err(AppError::Conflict(
                "Codex providers changed during MultiRouter projection".to_string(),
            ));
        }
        Ok(())
    };
    verify_provider_revision()?;
    ensure_compiled_projection(
        db,
        &artifact,
        refresh,
        publish,
        verify,
        verify_provider_revision,
    )
}

fn ensure_compiled_projection(
    db: &Database,
    artifact: &CodexRoutingProjectionArtifact,
    refresh: ProjectionRefresh<'_>,
    mut publish: impl FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
    mut verify: impl FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
    verify_inputs: impl Fn() -> Result<(), AppError>,
) -> Result<CodexRoutingProjectionStatus, AppError> {
    let mut matches_live = || {
        let matches = verify(artifact)
            .is_ok_and(|readback| readback.agrees_with(&artifact.dependency_fingerprint));
        verify_inputs()?;
        Ok::<_, AppError>(matches)
    };
    match refresh {
        ProjectionRefresh::ReuseReady | ProjectionRefresh::ReuseVerifiedLive => {
            // A takeover can already have written the current live projection.
            // Official refresh can recover a missing or malformed receipt from
            // verified outputs.
            let recover_receipt = matches!(refresh, ProjectionRefresh::ReuseVerifiedLive);
            let ready_status =
                read_saved_projection_status(db, &artifact.router_provider_id, recover_receipt)?
                    .filter(|status| {
                        status.state == ProjectionState::Ready
                            && status.dependency_fingerprint == artifact.dependency_fingerprint
                    });
            if (ready_status.is_some() || recover_receipt) && matches_live()? {
                if let Some(status) = ready_status {
                    return Ok(status);
                }
                let status = projection_status(artifact, ProjectionState::Ready, None, None);
                write_projection_status(db, &status)?;
                return Ok(status);
            }
        }
        ProjectionRefresh::VerifyActivation(_) if matches_live()? => {
            let status = projection_status(artifact, ProjectionState::Ready, None, None);
            write_projection_status(db, &status)?;
            return Ok(status);
        }
        ProjectionRefresh::ForcePublish | ProjectionRefresh::VerifyActivation(_) => {}
    }

    let published = publish(artifact);
    verify_inputs()?;
    let status = match published {
        Ok(read_back) if read_back.agrees_with(&artifact.dependency_fingerprint) => {
            projection_status(artifact, ProjectionState::Ready, None, None)
        }
        Ok(_) => projection_status(
            artifact,
            ProjectionState::Pending,
            Some("projection_readback_mismatch"),
            Some("Codex MultiRouter projection read-back did not match the current Provider dependencies; retry is available"),
        ),
        Err(_) => projection_status(
            artifact,
            ProjectionState::Pending,
            Some("projection_publish_failed"),
            Some("Codex MultiRouter projection publish failed; the database remains authoritative and retry is available"),
        ),
    };
    write_projection_status(db, &status)?;
    Ok(status)
}

pub fn read_projection_status(
    db: &Database,
    router_provider_id: &str,
) -> Result<Option<CodexRoutingProjectionStatus>, AppError> {
    read_saved_projection_status(db, router_provider_id, false)
}

fn read_saved_projection_status(
    db: &Database,
    router_provider_id: &str,
    recover_malformed: bool,
) -> Result<Option<CodexRoutingProjectionStatus>, AppError> {
    let Some(serialized) = db.get_setting(&projection_setting_key(router_provider_id))? else {
        return Ok(None);
    };
    match serde_json::from_str(&serialized) {
        Ok(status) => Ok(Some(status)),
        Err(_) if recover_malformed => Ok(None),
        Err(error) => Err(AppError::Database(format!(
            "Failed to parse Codex MultiRouter projection status for {router_provider_id}: {error}"
        ))),
    }
}

fn write_projection_status(
    db: &Database,
    status: &CodexRoutingProjectionStatus,
) -> Result<(), AppError> {
    let serialized = serde_json::to_string(status).map_err(|error| {
        AppError::Database(format!(
            "Failed to serialize Codex MultiRouter projection status: {error}"
        ))
    })?;
    db.set_setting(
        &projection_setting_key(&status.router_provider_id),
        &serialized,
    )
}

fn projection_setting_key(router_provider_id: &str) -> String {
    format!("{PROJECTION_SETTING_PREFIX}{router_provider_id}")
}

pub(crate) fn build_projection_artifact(
    db: &Database,
    router_provider_id: &str,
) -> Result<CodexRoutingProjectionArtifact, AppError> {
    build_projection_artifact_with_orchestration(db, router_provider_id)
        .map(|(artifact, _)| artifact)
}

fn build_projection_artifact_with_orchestration(
    db: &Database,
    router_provider_id: &str,
) -> Result<
    (
        CodexRoutingProjectionArtifact,
        crate::orchestration::Settings,
    ),
    AppError,
> {
    let providers = db.get_all_providers("codex")?.into_iter().collect();
    build_projection_artifact_from_providers(db, router_provider_id, &providers)
}

fn build_projection_artifact_from_providers(
    db: &Database,
    router_provider_id: &str,
    providers: &HashMap<String, Provider>,
) -> Result<
    (
        CodexRoutingProjectionArtifact,
        crate::orchestration::Settings,
    ),
    AppError,
> {
    let (router, plan, compiled) = compile_saved_router(router_provider_id, providers)?;
    let orchestration = db.get_orchestration_settings()?.routable_settings(db)?;
    let common_reasoning_effort =
        crate::services::provider::codex_common_reasoning_effort(db, router)?;
    let dependency_fingerprint = projection_dependency_fingerprint(
        router,
        &compiled,
        &plan,
        &orchestration,
        common_reasoning_effort,
    );
    let mut projection_settings =
        projection_settings(router, &compiled, &plan, &dependency_fingerprint);
    orchestration.project_settings(&mut projection_settings);
    let mut orchestration_catalog = json!({"models": []});
    orchestration.project_catalog(&mut orchestration_catalog);
    let orchestration_models = orchestration_catalog["models"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let artifact = CodexRoutingProjectionArtifact {
        router_provider_id: router.id.clone(),
        dependency_fingerprint,
        projection_settings,
        compiled,
        orchestration_models,
        common_reasoning_effort,
    };
    Ok((artifact, orchestration))
}

/// Derive the workspace catalog from the saved Router and its current target providers.
pub(crate) fn get_codex_multirouter_model_catalog(
    db: &Database,
    router_provider_id: &str,
) -> Result<CodexMultiRouterModelCatalog, AppError> {
    let providers = db.get_all_providers("codex")?.into_iter().collect();
    let (router, plan, compiled) = compile_saved_router(router_provider_id, &providers)?;
    let mut source_order = compiled.model_catalog.iter().collect::<Vec<_>>();
    source_order.sort_unstable_by_key(|model| model.source_index);
    Ok(CodexMultiRouterModelCatalog {
        router_provider_id: router.id.clone(),
        model_catalog: projection_model_catalog(router, &compiled, &plan),
        source_model_order: source_order
            .into_iter()
            .map(|model| model.visible_model.clone())
            .collect(),
        routes: projection_route_diagnostics(&compiled),
    })
}

fn compile_saved_router<'a>(
    router_provider_id: &str,
    providers: &'a HashMap<String, Provider>,
) -> Result<(&'a Provider, CodexRoutingConfigV2, CompiledCodexRoutingPlan), AppError> {
    let router = providers.get(router_provider_id).ok_or_else(|| {
        AppError::Message(format!(
            "Codex MultiRouter provider not found: {router_provider_id}"
        ))
    })?;
    let routing = router
        .settings_config
        .get("codexRouting")
        .ok_or_else(|| AppError::Message("Provider does not contain codexRouting".to_string()))?;
    let document = CodexRoutingDocument::parse(routing)
        .map_err(|error| AppError::Message(format!("{}: {}", error.code, error.message)))?;
    let CodexRoutingDocument::V2(plan) = document else {
        return Err(AppError::Message(
            "Codex MultiRouter projection requires schemaVersion 2".to_string(),
        ));
    };
    let compiled = compile_v2(&plan, providers)
        .map_err(|error| AppError::Message(format!("{}: {}", error.code, error.message)))?;
    Ok((router, plan, compiled))
}

/// Materialize Provider-owned model facts for schema-v2 consumers without persisting the
/// derived catalog back into the Router record.
pub(crate) fn effective_settings_for_candidate(
    db: &Database,
    candidate: &Provider,
    strict_router_references: bool,
) -> Result<Value, AppError> {
    let mut providers = db
        .get_all_providers("codex")?
        .into_iter()
        .collect::<HashMap<_, _>>();
    providers.insert(candidate.id.clone(), candidate.clone());
    effective_settings_for_candidate_with_providers(candidate, strict_router_references, &providers)
}

/// Build the Router's effective settings against an already prepared Provider snapshot.
///
/// Provider mutations use this before opening the SQLite transaction so dependent V2
/// subagent profile changes can be committed atomically with the Provider facts that produced
/// them. Callers must include `candidate` and every referenced target Provider in `providers`.
pub(crate) fn effective_settings_for_candidate_with_providers(
    candidate: &Provider,
    strict_router_references: bool,
    providers: &HashMap<String, Provider>,
) -> Result<Value, AppError> {
    let Some(routing) = candidate.settings_config.get("codexRouting") else {
        return Ok(candidate.settings_config.clone());
    };
    let document = CodexRoutingDocument::parse(routing)
        .map_err(|error| AppError::InvalidInput(format!("{}: {}", error.code, error.message)))?;
    let CodexRoutingDocument::V2(plan) = document else {
        return Ok(candidate.settings_config.clone());
    };
    let compiled = if strict_router_references {
        compile_v2_strict(&plan, providers)
    } else {
        compile_v2(&plan, providers)
    }
    .map_err(|error| AppError::InvalidInput(format!("{}: {}", error.code, error.message)))?;
    Ok(effective_settings_for_compiled_candidate(
        candidate, &plan, &compiled,
    ))
}

/// Materialize settings from a candidate and its compilation in the same Provider snapshot.
pub(super) fn effective_settings_for_compiled_candidate(
    candidate: &Provider,
    plan: &CodexRoutingConfigV2,
    compiled: &CompiledCodexRoutingPlan,
) -> Value {
    let dependency_fingerprint = projection_dependency_fingerprint(
        candidate,
        compiled,
        plan,
        &crate::orchestration::Settings::default(),
        None,
    );
    projection_settings(candidate, compiled, plan, &dependency_fingerprint)
}

fn projection_dependency_fingerprint(
    router: &Provider,
    compiled: &CompiledCodexRoutingPlan,
    plan: &super::schema::CodexRoutingConfigV2,
    orchestration: &crate::orchestration::Settings,
    common_reasoning_effort: Option<crate::proxy::providers::codex_reasoning::CodexReasoningEffort>,
) -> String {
    short_value_hash(Some(&json!({
        "routing": compiled.dependency_fingerprint,
        "subagentTemplateRevision": SUBAGENT_PROJECTION_TEMPLATE_REVISION,
        // Hash the canonical policy, including parent-only selection changes.
        // Custom role text stays in this hash input, never in diagnostics.
        "subagentVersion": if plan.subagent_version.as_deref() == Some("v1") { "v1" } else { "v2" },
        "subagentV2": plan.subagent_v2,
        "webSearchEnabled": router.settings_config.pointer("/hostedTools/webSearch/enabled")
            .and_then(Value::as_bool).unwrap_or(true),
        "orchestration": orchestration,
        "commonReasoningEffort": common_reasoning_effort
    })))
}

fn projection_settings(
    router: &Provider,
    compiled: &CompiledCodexRoutingPlan,
    plan: &CodexRoutingConfigV2,
    dependency_fingerprint: &str,
) -> Value {
    let mut settings = router.settings_config.clone();
    // The canonical catalog owns this projection. Never carry a stale legacy
    // `model_catalog` alongside it, even when this direct effective-settings
    // path is called before mutation cleanup runs.
    if let Some(object) = settings.as_object_mut() {
        object.remove("model_catalog");
    }
    settings["modelCatalog"] = projection_model_catalog(router, compiled, plan);
    settings["codexRoutingProjection"] = json!({
        "dependencyFingerprint": dependency_fingerprint,
        "routerProviderId": router.id
    });
    settings
}

fn projection_model_catalog(
    router: &Provider,
    compiled: &CompiledCodexRoutingPlan,
    plan: &CodexRoutingConfigV2,
) -> Value {
    let models = projected_model_entries(compiled);
    let mut catalog = json!({
        "models": models,
        "spawnAgentModels": compiled.spawn_agent_models,
        "displayNameStyle": router.settings_config.pointer("/codexRouting/modelDisplayStyle")
            .and_then(Value::as_str).unwrap_or("provider-model")
    });
    if let Some(effort) = supported_router_default_effort(plan, &compiled.model_catalog) {
        catalog["defaultReasoningEffort"] = json!(effort);
    }
    catalog
}

/// Merge only fields owned by the compiled projection into effective/live settings.
/// Common config, authentication, and other user-owned fields must stay untouched.
pub(crate) fn apply_projection_owned_settings(target: &mut Value, projection: &Value) {
    for key in ["modelCatalog", "codexRoutingProjection"] {
        if let Some(value) = projection.get(key).cloned() {
            target[key] = value;
        }
    }
}

fn projected_model_entries(compiled: &CompiledCodexRoutingPlan) -> Vec<Value> {
    compiled
        .model_catalog
        .iter()
        .map(|model| projected_model_entry(model, model.sort_index))
        .collect()
}

fn projected_model_entry(model: &CompiledCodexModel, sort_index: Option<usize>) -> Value {
    let mut entry = Map::new();
    entry.insert(
        "model".to_string(),
        Value::String(model.visible_model.clone()),
    );
    if let Some(sort_index) = sort_index {
        entry.insert("sortIndex".to_string(), Value::from(sort_index));
    }
    entry.insert(
        "upstreamModel".to_string(),
        Value::String(model.upstream_model.clone()),
    );
    entry.insert(
        "displayName".to_string(),
        Value::String(model.display_name.clone()),
    );
    entry.insert(
        "apiFormat".to_string(),
        Value::String(model.api_format.clone()),
    );
    entry.insert(
        "apiFormatSource".to_string(),
        Value::String(model.api_format_source.clone()),
    );
    // Derived provenance: grouping uses the canonical target identity, never
    // a display name shared by unrelated providers. Source catalogs do not own
    // or persist this Router projection field.
    entry.insert(
        "targetProviderId".to_string(),
        Value::String(model.target_provider_id.clone()),
    );
    entry.insert(
        "providerName".to_string(),
        Value::String(model.target_provider_name.clone()),
    );
    if let Some(context_window) = model.capability_summary.context_window {
        entry.insert("contextWindow".to_string(), Value::from(context_window));
    }
    if !model.capability_summary.input_modalities.is_empty() {
        entry.insert(
            "inputModalities".to_string(),
            Value::from(model.capability_summary.input_modalities.clone()),
        );
    }
    if let Some(reasoning) = model.capability_summary.reasoning.clone() {
        entry.insert("reasoning".to_string(), reasoning);
    }
    if let Some(cache) = model.capability_summary.codex_cache.clone() {
        entry.insert("codexCache".to_string(), cache);
    }
    if let Some(supports_parallel_tool_calls) =
        model.capability_summary.supports_parallel_tool_calls
    {
        entry.insert(
            "supportsParallelToolCalls".to_string(),
            Value::Bool(supports_parallel_tool_calls),
        );
    }
    if let Some(base_instructions) = model.capability_summary.base_instructions.clone() {
        entry.insert(
            "baseInstructions".to_string(),
            Value::String(base_instructions),
        );
    }
    if let Some(codex_ultra) = model.capability_summary.codex_ultra.clone() {
        entry.insert("codexUltra".to_string(), codex_ultra);
    }
    if let Some(format) = model.capability_summary.reasoning_summary_format.clone() {
        entry.insert("reasoningSummaryFormat".to_string(), Value::String(format));
    }
    if let Some(default_summary) = model.capability_summary.default_reasoning_summary.clone() {
        entry.insert(
            "defaultReasoningSummary".to_string(),
            Value::String(default_summary),
        );
    }
    Value::Object(entry)
}

fn projection_status(
    artifact: &CodexRoutingProjectionArtifact,
    state: ProjectionState,
    error_code: Option<&str>,
    error: Option<&str>,
) -> CodexRoutingProjectionStatus {
    CodexRoutingProjectionStatus {
        schema_version: 1,
        router_provider_id: artifact.router_provider_id.clone(),
        state,
        dependency_fingerprint: artifact.dependency_fingerprint.clone(),
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        warnings: artifact
            .compiled
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect(),
        routes: projection_route_diagnostics(&artifact.compiled),
        last_error_code: error_code.map(str::to_string),
        last_error: error.map(str::to_string),
    }
}

fn projection_route_diagnostics(
    compiled: &CompiledCodexRoutingPlan,
) -> Vec<ProjectionRouteDiagnostic> {
    let routes = compiled
        .routes
        .iter()
        .map(|route| (route.id.as_str(), route))
        .collect::<HashMap<_, _>>();
    compiled
        .model_catalog
        .iter()
        .filter_map(|model| {
            let route = routes.get(model.route_id.as_str())?;
            Some(ProjectionRouteDiagnostic {
                route_id: model.route_id.clone(),
                route_label: route.label.clone(),
                target_provider_id: model.target_provider_id.clone(),
                target_provider_name: model.target_provider_name.clone(),
                visible_model: model.visible_model.clone(),
                canonical_model: model.canonical_model.clone(),
                upstream_model: model.upstream_model.clone(),
                api_format: model.api_format.clone(),
                api_format_source: model.api_format_source.clone(),
                auth_owner: auth_owner(route.auth_policy.source).to_string(),
                capability_sources: ProjectionCapabilitySources {
                    context_window: model.capability_summary.context_window_source.clone(),
                    input_modalities: model.capability_summary.input_modalities_source.clone(),
                    reasoning: model.capability_summary.reasoning_source.clone(),
                    codex_cache: model.capability_summary.codex_cache_source.clone(),
                },
            })
        })
        .collect()
}

fn auth_owner(source: CodexRouteAuthSource) -> &'static str {
    match source {
        CodexRouteAuthSource::ProviderConfig => "provider_config",
        CodexRouteAuthSource::ManagedAccount => "managed_account",
        CodexRouteAuthSource::ManagedCodexOauth => "managed_codex_oauth",
        CodexRouteAuthSource::NativeCodexAuth => "native_codex_auth",
        CodexRouteAuthSource::AccountPool => "account_pool",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::provider::{Provider, ProviderMeta};
    use serde_json::json;
    use std::cell::Cell;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn target(api_format: &str) -> Provider {
        let mut provider = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "base_url": "https://qwen.example/v1",
                "auth": {"OPENAI_API_KEY": "secret-must-not-leak"},
                "modelCatalog": {"models": [{
                    "model": "qwen3.8",
                    "inputModalities": ["text"],
                    "contextWindow": 262144
                }]}
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some(api_format.to_string()),
            ..Default::default()
        });
        provider
    }

    fn router() -> Provider {
        Provider::with_id(
            "router".to_string(),
            "MultiRouter".to_string(),
            json!({
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "spawnAgentModels": ["qwen3.8", "removed"],
                    "defaultRouteId": "qwen",
                    "routes": [{
                        "id": "qwen",
                        "label": "Qwen route",
                        "enabled": true,
                        "targetProviderId": "qwen",
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        )
    }

    #[test]
    fn effective_candidate_settings_removes_stale_legacy_catalog_when_projecting() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &target("openai_responses"))
            .expect("save target");
        let mut router = router();
        router.settings_config["model_catalog"] = json!({
            "models": [{"model": "stale-legacy-model"}]
        });

        let effective = effective_settings_for_candidate(&db, &router, true)
            .expect("compile effective settings");

        assert!(
            effective.get("model_catalog").is_none(),
            "canonical projection must remove the stale legacy catalog"
        );
        assert_eq!(
            effective.pointer("/modelCatalog/models/0/model"),
            Some(&json!("qwen3.8"))
        );
    }
    #[test]
    fn effective_candidate_settings_compile_provider_catalog_without_router_snapshot() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &target("openai_responses"))
            .expect("save target");
        let router = router();
        assert!(router.settings_config.get("modelCatalog").is_none());

        let effective = effective_settings_for_candidate(&db, &router, true)
            .expect("compile effective settings");

        assert_eq!(
            effective.pointer("/modelCatalog/models/0/model"),
            Some(&json!("qwen3.8"))
        );
        assert_eq!(
            effective.pointer("/modelCatalog/models/0/contextWindow"),
            Some(&json!(262144))
        );
        assert_eq!(
            effective.pointer("/modelCatalog/spawnAgentModels"),
            Some(&json!(["qwen3.8"]))
        );
    }

    fn save_fixture(db: &Database, api_format: &str) {
        db.save_provider("codex", &router()).expect("save router");
        db.save_provider("codex", &target(api_format))
            .expect("save target");
    }

    fn ensure_mocked_projection_with_publisher<F>(
        db: &Database,
        router_provider_id: &str,
        force: bool,
        publish: F,
    ) -> Result<CodexRoutingProjectionStatus, AppError>
    where
        F: FnMut(&CodexRoutingProjectionArtifact) -> Result<ProjectionReadBack, String>,
    {
        ensure_projection_with_publisher_and_verifier(
            db,
            router_provider_id,
            ProjectionRefresh::for_ensure(force),
            publish,
            |artifact| {
                Ok(ProjectionReadBack::verified(
                    artifact.dependency_fingerprint.clone(),
                ))
            },
        )
    }

    #[test]
    #[serial_test::serial]
    fn activation_verification_recompiles_for_stale_inputs_or_live_drift() {
        let _ = crate::reasoning_capabilities::catalog::global_library();
        let compilation_count = super::super::compiler::router_compilation_count;
        for cause in [
            "provider",
            "routing",
            "orchestration",
            "common config",
            "missing revision",
            "live drift",
        ] {
            let db = Database::memory().expect("memory db");
            save_fixture(&db, "openai_responses");
            db.set_current_provider("codex", "router")
                .expect("activate router");
            let mut written =
                ActivationProjection::build(&db, "router").expect("compile initial projection");
            assert!(
                written.inputs.is_some(),
                "activation fixture needs revisions"
            );
            match cause {
                "provider" => db
                    .save_provider("codex", &target("openai_chat"))
                    .expect("edit target"),
                "routing" => {
                    written.inputs.as_mut().unwrap().1.revision =
                        super::super::compile_inputs::RoutingInputsRevision::for_test(u64::MAX);
                }
                "orchestration" => db
                    .save_orchestration_settings(&crate::orchestration::fixture())
                    .expect("change orchestration"),
                "common config" => db
                    .set_config_snippet(
                        "codex",
                        Some("model_reasoning_effort = \"high\"".to_string()),
                    )
                    .expect("change Common Config"),
                "missing revision" => written.inputs = None,
                "live drift" => {}
                _ => unreachable!(),
            }
            let compilations_before = compilation_count();
            let readbacks = Cell::new(0);
            let publications = Cell::new(0);
            let status = ensure_projection_with_publisher_and_verifier(
                &db,
                "router",
                ProjectionRefresh::VerifyActivation(Some(&written)),
                |artifact| {
                    publications.set(publications.get() + 1);
                    Ok(ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ))
                },
                |_| {
                    readbacks.set(readbacks.get() + 1);
                    Err("picker cache drift".into())
                },
            )
            .expect("verify and repair activation");
            assert_eq!(status.state, ProjectionState::Ready, "{cause}");
            assert_eq!(compilation_count() - compilations_before, 1, "{cause}");
            assert_eq!(publications.get(), 1, "{cause}");
            assert_eq!(
                readbacks.get(),
                if cause == "live drift" { 2 } else { 1 },
                "{cause}"
            );
        }
    }

    #[test]
    fn projection_publishes_enabled_orchestration_aliases_into_codex_catalog() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        for (app, model) in [("claude", "planner"), ("codex", "worker")] {
            db.save_provider(
                app,
                &Provider::with_id(
                    "same".into(),
                    "Role".into(),
                    json!({"modelCatalog": {"models": [{"model": model}]}}),
                    None,
                ),
            )
            .unwrap();
        }
        db.save_orchestration_settings(&crate::orchestration::fixture())
            .expect("save orchestration settings");

        let artifact = build_projection_artifact(&db, "router")
            .expect("build projection with orchestration aliases");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected catalog models");

        assert!(models.iter().any(|model| {
            model["model"] == "ccsm-orch/test"
                && model["role"] == "profile"
                && model["orchestrationProfileId"] == "test"
        }));
        assert!(models.iter().any(|model| {
            model["model"] == "ccsm-role/test/worker"
                && model["role"] == "worker"
                && model["orchestrationProfileId"] == "test"
        }));
    }

    #[test]
    fn subagent_governance_fingerprint_tracks_canonical_policy_without_changing_catalog() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        let mut router = router();
        router.settings_config["codexRouting"]["subagentVersion"] = json!("v1");
        db.save_provider("codex", &router).expect("save v1");
        let baseline = build_projection_artifact(&db, "router").expect("baseline");
        let baseline_settings = router.settings_config.clone();
        let baseline_catalog = baseline.projection_settings["modelCatalog"].clone();
        let mut previous = baseline.dependency_fingerprint;

        let policies = [
            json!({"subagentVersion": "v2"}),
            json!({"subagentVersion": "v2", "subagentV2": {
                "schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {}
            }}),
            json!({"subagentVersion": "v2", "subagentV2": {
                "schemaVersion": 2, "selectionPolicy": "official_first", "profiles": {}
            }}),
            json!({"subagentVersion": "v2", "subagentV2": {
                "schemaVersion": 2, "selectionPolicy": "official_first", "profiles": {
                    "qwen": {
                        "model": "qwen3.8", "enabled": true,
                        "questionnaire": {
                            "taskStrengths": ["repository_exploration"],
                            "optimization": "balanced", "writeScope": "read_only",
                            "preference": "eligible"
                        },
                        "reasoning": {"policy": "model_default"},
                        "overrides": {"developerInstructions": "Collect delegated evidence."}
                    }
                }
            }}),
        ];
        for policy in policies {
            router.settings_config = baseline_settings.clone();
            let routing = router.settings_config["codexRouting"]
                .as_object_mut()
                .unwrap();
            routing.extend(policy.as_object().unwrap().clone());
            let canonical = router.settings_config.clone();
            db.save_provider("codex", &router).expect("save policy");
            let artifact = build_projection_artifact(&db, "router").expect("policy projection");
            assert_ne!(
                artifact.dependency_fingerprint, previous,
                "Sub-Agent policy must invalidate projection"
            );
            assert_eq!(
                artifact.projection_settings["modelCatalog"],
                baseline_catalog
            );
            assert_eq!(
                router.settings_config, canonical,
                "fingerprinting must not rewrite canonical profiles"
            );
            assert!(!artifact
                .dependency_fingerprint
                .contains("Collect delegated evidence."));
            previous = artifact.dependency_fingerprint;
        }
    }

    #[test]
    fn subagent_governance_fingerprint_invalidates_pre_governance_receipts() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        let artifact = build_projection_artifact(&db, "router").expect("projection");
        let router = router();
        let old_fingerprint = short_value_hash(Some(&json!({
            "routing": artifact.compiled.dependency_fingerprint,
            "webSearchEnabled": router.settings_config.pointer("/hostedTools/webSearch/enabled")
                .and_then(Value::as_bool).unwrap_or(true),
            "orchestration": db.get_orchestration_settings().unwrap().routable_settings(&db).unwrap(),
            "commonReasoningEffort": artifact.common_reasoning_effort()
        })));
        assert_ne!(
            artifact.dependency_fingerprint, old_fingerprint,
            "old ready receipts must not skip the governance template upgrade"
        );
    }

    #[test]
    fn fingerprint_mismatch_rebuilds_projection_from_latest_provider() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        let calls = Cell::new(0);
        let first = ensure_mocked_projection_with_publisher(&db, "router", false, |artifact| {
            calls.set(calls.get() + 1);
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("first projection");
        assert_eq!(first.state, ProjectionState::Ready);
        assert_eq!(calls.get(), 1);

        let unchanged = ensure_mocked_projection_with_publisher(&db, "router", false, |_| {
            panic!("matching ready projection must not be republished")
        })
        .expect("unchanged projection");
        assert_eq!(
            unchanged.dependency_fingerprint,
            first.dependency_fingerprint
        );

        db.save_provider("codex", &target("openai_responses"))
            .expect("update target");
        let changed = ensure_mocked_projection_with_publisher(&db, "router", false, |artifact| {
            calls.set(calls.get() + 1);
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("changed projection");
        assert_eq!(changed.state, ProjectionState::Ready);
        assert_ne!(changed.dependency_fingerprint, first.dependency_fingerprint);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn matching_ready_projection_requires_current_readback_before_skipping_publish() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        ensure_mocked_projection_with_publisher(&db, "router", false, |artifact| {
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("seed ready projection");
        let publications = Cell::new(0);
        let verifications = Cell::new(0);

        for expected in ["valid", "drift", "unreadable"] {
            let status = ensure_projection_with_publisher_and_verifier(
                &db,
                "router",
                ProjectionRefresh::ReuseReady,
                |artifact| {
                    publications.set(publications.get() + 1);
                    Ok(ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ))
                },
                |artifact| {
                    verifications.set(verifications.get() + 1);
                    let mut proof =
                        ProjectionReadBack::verified(artifact.dependency_fingerprint.clone());
                    match expected {
                        "valid" => Ok(proof),
                        "drift" => {
                            proof.catalog_verified = false;
                            Ok(proof)
                        }
                        "unreadable" => Err("projection cannot be read".to_string()),
                        _ => unreachable!(),
                    }
                },
            )
            .expect("verify or repair cached projection");
            assert_eq!(status.state, ProjectionState::Ready);
            assert_eq!(
                publications.get(),
                match expected {
                    "valid" => 0,
                    "drift" => 1,
                    "unreadable" => 2,
                    _ => unreachable!(),
                }
            );
        }
        assert_eq!(verifications.get(), 3);
    }

    #[test]
    fn public_catalog_commit_shares_the_projection_publication_lock() {
        commit_public_catalog_snapshot(assert_projection_publication_locked);

        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        ensure_mocked_projection_with_publisher(&db, "router", true, |artifact| {
            assert_projection_publication_locked();
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("publish and prove projection");
    }

    #[test]
    fn projection_rejects_provider_revision_change_during_publish() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");

        let error = ensure_projection_with_publisher_and_verifier(
            &db,
            "router",
            ProjectionRefresh::ForcePublish,
            |artifact| {
                // The publisher rereads provider classification from the DB.
                // Changing a Provider here must invalidate the artifact before
                // the old fingerprint can be recorded as Ready.
                db.save_provider("codex", &target("openai_chat"))
                    .expect("mutate Provider during publication");
                Ok(ProjectionReadBack::verified(
                    artifact.dependency_fingerprint.clone(),
                ))
            },
            |artifact| {
                Ok(ProjectionReadBack::verified(
                    artifact.dependency_fingerprint.clone(),
                ))
            },
        )
        .expect_err("a concurrent Provider mutation must invalidate publication");

        assert!(
            error
                .to_string()
                .contains("Codex providers changed during MultiRouter projection"),
            "unexpected revision conflict: {error}"
        );
        assert!(
            read_projection_status(&db, "router")
                .expect("read projection status")
                .is_none(),
            "stale publication must not persist a Ready receipt"
        );
    }

    #[test]
    fn saved_search_toggle_invalidates_projection_cache_only_when_mode_changes() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        let calls = Cell::new(0);
        for (enabled, expected_calls) in [
            (None, 1),
            (Some(true), 1),
            (Some(false), 2),
            (Some(false), 2),
            (Some(true), 3),
        ] {
            let mut router = router();
            if let Some(enabled) = enabled {
                router.settings_config["hostedTools"] = json!({"webSearch": {"enabled": enabled}});
            }
            db.save_provider("codex", &router).expect("save toggle");
            let status =
                ensure_mocked_projection_with_publisher(&db, &router.id, false, |artifact| {
                    calls.set(calls.get() + 1);
                    Ok(ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ))
                })
                .expect("project search mode");
            assert_eq!(status.state, ProjectionState::Ready);
            assert_eq!(calls.get(), expected_calls);
        }
    }

    #[test]
    fn projection_keeps_only_routable_spawn_agent_models() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");

        assert_eq!(
            artifact.projection_settings["modelCatalog"]["spawnAgentModels"],
            json!(["qwen3.8"])
        );
    }

    #[test]
    fn projection_ignores_stale_router_catalog_order_and_uses_provider_order() {
        let db = Database::memory().expect("memory db");
        let mut router = router();
        router.settings_config["modelCatalog"] = json!({
            "models": [
                {"model": "qwen-b", "sortIndex": 0},
                {"model": "qwen-a", "sortIndex": 1}
            ],
            "spawnAgentModels": ["qwen-b"]
        });
        let target = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "base_url": "https://qwen.example/v1",
                "modelCatalog": {"models": [
                    {"model": "qwen-a", "sortIndex": 0},
                    {"model": "qwen-b", "sortIndex": 1}
                ]}
            }),
            None,
        );
        db.save_provider("codex", &router)
            .expect("save router with custom order");
        db.save_provider("codex", &target)
            .expect("save target with custom order");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");
        assert_eq!(
            models
                .iter()
                .map(|model| model["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["qwen-a", "qwen-b"]
        );
        assert!(models.iter().all(|model| model.get("sortIndex").is_none()));

        router.settings_config["codexRouting"]["modelOrder"] = json!(["qwen-b", "qwen-a"]);
        db.save_provider("codex", &router)
            .expect("save Router order");
        let workspace = get_codex_multirouter_model_catalog(&db, &router.id)
            .expect("read saved workspace catalog");
        let current = build_projection_artifact(&db, &router.id).expect("live projection artifact");
        assert_eq!(
            workspace.model_catalog,
            current.projection_settings["modelCatalog"]
        );
        assert_eq!(
            workspace.routes,
            projection_route_diagnostics(&current.compiled)
        );
        assert_eq!(workspace.routes[0].visible_model, "qwen-b");
        assert_eq!(workspace.source_model_order, ["qwen-a", "qwen-b"]);
    }

    #[test]
    fn projection_ignores_source_sort_indexes_when_router_has_no_custom_order() {
        let db = Database::memory().expect("memory db");
        let router = router();
        let target = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "base_url": "https://qwen.example/v1",
                "modelCatalog": {"models": [
                    {"model": "qwen-a", "sortIndex": 1},
                    {"model": "qwen-b", "sortIndex": 0}
                ]}
            }),
            None,
        );
        db.save_provider("codex", &router)
            .expect("save router without custom order");
        db.save_provider("codex", &target)
            .expect("save target with source order");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");
        assert_eq!(
            models
                .iter()
                .map(|model| model["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["qwen-a", "qwen-b"]
        );
        assert!(models.iter().all(|model| model.get("sortIndex").is_none()));
    }

    #[test]
    fn projection_carries_router_order_raw_presentation_effort_and_protocol_provenance() {
        let db = Database::memory().unwrap();
        let mut router = router();
        router.settings_config["codexRouting"]["modelOrder"] = json!(["b", "a"]);
        router.settings_config["codexRouting"]["modelDisplayStyle"] = json!("model-provider");
        router.settings_config["codexRouting"]["defaultReasoningEffort"] = json!("high");
        let mut source = target("openai_responses");
        source.settings_config["modelCatalog"]["models"] = json!([
            {"model": "a", "sortIndex": 0},
            {"model": "b", "displayName": "Friendly B", "apiFormat": "openai_chat",
             "reasoning": {"supportedEfforts": ["low", "high"], "defaultEffort": "low"}}
        ]);
        db.save_provider("codex", &router).unwrap();
        db.save_provider("codex", &source).unwrap();
        let artifact = build_projection_artifact(&db, "router").unwrap();
        let catalog = &artifact.projection_settings["modelCatalog"];
        assert_eq!(catalog["models"][0]["model"], "b");
        assert_eq!(catalog["models"][0]["sortIndex"], 0);
        assert_eq!(catalog["models"][0]["displayName"], "Friendly B");
        assert_eq!(catalog["models"][0]["providerName"], "Qwen");
        assert_eq!(catalog["models"][0]["targetProviderId"], "qwen");
        assert_eq!(catalog["models"][1]["targetProviderId"], "qwen");
        assert_eq!(catalog["models"][0]["apiFormatSource"], "provider_model");
        assert_eq!(catalog["displayNameStyle"], "model-provider");
        assert_eq!(catalog["defaultReasoningEffort"], "high");
        assert_eq!(
            db.get_provider_by_id("qwen", "codex")
                .unwrap()
                .unwrap()
                .settings_config,
            source.settings_config
        );
    }

    #[test]
    fn projection_drops_sort_indexes_when_custom_order_is_reset() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");

        assert!(models.iter().all(|model| {
            model
                .as_object()
                .is_some_and(|entry| !entry.contains_key("sortIndex"))
        }));
    }

    #[test]
    fn publish_failure_persists_pending_and_retry_recovers() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");

        let pending = ensure_mocked_projection_with_publisher(&db, "router", false, |_| {
            Err("injected catalog write failure".to_string())
        })
        .expect("pending status is diagnostic, not lost");
        assert_eq!(pending.state, ProjectionState::Pending);
        assert_eq!(
            pending.last_error_code.as_deref(),
            Some("projection_publish_failed")
        );
        assert!(!pending
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("secret"));
        assert_eq!(
            read_projection_status(&db, "router")
                .expect("read status")
                .expect("stored pending")
                .state,
            ProjectionState::Pending
        );

        let ready = ensure_mocked_projection_with_publisher(&db, "router", true, |artifact| {
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("retry projection");
        assert_eq!(ready.state, ProjectionState::Ready);
        assert!(ready.last_error.is_none());
    }

    #[test]
    fn readback_fingerprint_mismatch_is_pending_not_ready() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");

        let status = ensure_mocked_projection_with_publisher(&db, "router", false, |_| {
            Ok(ProjectionReadBack::verified(
                "stale-fingerprint".to_string(),
            ))
        })
        .expect("mismatch status");

        assert_eq!(status.state, ProjectionState::Pending);
        assert_eq!(
            status.last_error_code.as_deref(),
            Some("projection_readback_mismatch")
        );
    }

    #[test]
    fn diagnostics_are_secret_free_and_explain_effective_sources() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        let status = ensure_mocked_projection_with_publisher(&db, "router", false, |artifact| {
            Ok(ProjectionReadBack::verified(
                artifact.dependency_fingerprint.clone(),
            ))
        })
        .expect("projection");
        let serialized = serde_json::to_string(&status).expect("serialize diagnostics");

        assert!(!serialized.contains("secret-must-not-leak"));
        assert!(!serialized.to_ascii_lowercase().contains("api_key"));
        assert_eq!(status.routes[0].target_provider_id, "qwen");
        assert_eq!(status.routes[0].target_provider_name, "Qwen");
        assert_eq!(status.routes[0].canonical_model, "qwen3.8");
        assert_eq!(status.routes[0].api_format, "openai_chat");
        assert_eq!(status.routes[0].api_format_source, "provider");
        assert_eq!(status.routes[0].auth_owner, "provider_config");
        assert_eq!(
            status.routes[0].capability_sources.context_window,
            "provider_model"
        );
    }

    #[test]
    fn inspect_reports_inactive_router_as_not_requiring_shared_projection() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");

        let inactive = inspect_codex_multirouter_projection(&db, "router")
            .expect("inspect inactive projection");
        assert_eq!(inactive.state, ProjectionState::NotRequired);
        assert_eq!(
            inactive.last_error_code.as_deref(),
            Some("projection_inactive")
        );
        assert!(read_projection_status(&db, "router")
            .expect("read status")
            .is_none());
    }

    #[test]
    fn inspect_active_projection_returns_none_for_a_direct_provider() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        db.set_current_provider("codex", "qwen")
            .expect("make direct provider current");

        assert!(inspect_active_codex_multirouter_projection(&db)
            .expect("inspect current provider")
            .is_none());
    }

    #[test]
    fn public_projection_publish_rejects_an_inactive_router() {
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_chat");
        db.set_current_provider("codex", "qwen")
            .expect("make target provider current instead of router");

        let error = ensure_codex_multirouter_projection(&db, "router", true)
            .expect_err("inactive router must not overwrite the shared live projection");

        assert!(error
            .to_string()
            .contains("codex_multirouter_projection_not_active"));
    }

    #[test]
    #[serial_test::serial]
    fn projection_retry_reuses_provider_inputs_for_ready_and_drift_repair() {
        use crate::codex_config::{
            codex_catalog_publication_count, codex_projection_input_work_counts,
            get_codex_model_catalog_path, get_codex_models_cache_path,
            write_codex_live_config_atomic,
        };

        let _home = crate::config::TestHomeGuard::new();
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        db.set_current_provider("codex", "router")
            .expect("activate router");
        write_codex_live_config_atomic(Some(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        ))
        .expect("seed live config");
        crate::config::write_json_file(
            &get_codex_models_cache_path(),
            &json!({
                "fetched_at": "2026-06-01T00:00:00.000000000Z",
                "etag": "official-cache",
                "client_version": "0.140.0",
                "models": [],
            }),
        )
        .expect("seed models cache");

        let initial = ensure_codex_multirouter_projection(&db, "router", true)
            .expect("publish initial projection");
        assert_eq!(initial.state, ProjectionState::Ready);

        let retry = |expected_publications| {
            let provider_reads = Database::codex_provider_list_read_count();
            let (classifications, reasoning_derivations) = codex_projection_input_work_counts();
            let publications = codex_catalog_publication_count();
            let status = ensure_codex_multirouter_projection(&db, "router", false)
                .expect("verify current or repair drifted projection");
            assert_eq!(status.state, ProjectionState::Ready);
            assert_eq!(
                status.dependency_fingerprint,
                initial.dependency_fingerprint
            );
            assert_eq!(
                Database::codex_provider_list_read_count() - provider_reads,
                1
            );
            let (after_classifications, after_reasoning_derivations) =
                codex_projection_input_work_counts();
            assert_eq!(after_classifications - classifications, 1);
            assert_eq!(after_reasoning_derivations - reasoning_derivations, 1);
            assert_eq!(
                codex_catalog_publication_count() - publications,
                expected_publications
            );
        };
        retry(0);
        std::fs::remove_file(get_codex_model_catalog_path()).expect("simulate catalog deletion");
        retry(1);
        assert!(get_codex_model_catalog_path().is_file());
    }

    #[test]
    #[serial_test::serial]
    fn common_config_edit_republishes_ready_router_without_provider_overlay() {
        use crate::codex_config::{
            get_codex_models_cache_path, read_codex_config_text, write_codex_live_config_atomic,
            CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID,
        };
        use toml_edit::{DocumentMut, Item};

        let _home = crate::config::TestHomeGuard::new();
        let db = Database::memory().expect("memory db");
        save_fixture(&db, "openai_responses");
        db.set_current_provider("codex", "router")
            .expect("activate router");
        write_codex_live_config_atomic(Some(
            r#"model = "qwen3.8"
model_provider = "codex_model_router_v2"

[features]
goal = false
memories = true
removed_flag = true

[mcp_servers.user]
command = "unchanged"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        ))
        .expect("seed existing Router takeover config");
        crate::config::write_json_file(
            &get_codex_models_cache_path(),
            &json!({
                "fetched_at": "2026-06-01T00:00:00.000000000Z",
                "etag": "official-cache",
                "client_version": "0.140.0",
                "models": [],
            }),
        )
        .expect("seed models cache");
        let initial = ensure_codex_multirouter_projection(&db, "router", true)
            .expect("publish initial projection");
        assert_eq!(initial.state, ProjectionState::Ready);
        let read_config = || {
            read_codex_config_text()
                .expect("read live config")
                .parse::<DocumentMut>()
                .expect("parse live config")
        };
        let before = read_config();
        assert_eq!(before["features"]["goal"].as_bool(), Some(false));
        let edit = CodexCommonConfigEdit::new(
            Some("[features]\ngoal = false\nmemories = false\nremoved_flag = true\n"),
            Some(
                r#"model = "do_not_apply"
model_provider = "do_not_apply"
model_catalog_json = "do_not_apply.json"
model_context_window = 1024

[features]
goal = true
memories = false

[mcp_servers.user]
command = "do_not_apply"
"#,
            ),
        )
        .expect("parse Common Config edit");

        let status = ensure_codex_multirouter_projection_with_provider_config_edit(
            &db,
            "router",
            false,
            None,
            Some(&edit),
        )
        .expect("publish Common Config edit on Ready projection");
        assert_eq!(status.state, ProjectionState::Ready);
        assert_eq!(
            status.dependency_fingerprint,
            initial.dependency_fingerprint
        );
        let after = read_config();
        assert_eq!(after["features"]["goal"].as_bool(), Some(true));
        assert_eq!(after["features"]["memories"].as_bool(), Some(true));
        assert!(after["features"].get("removed_flag").is_none());
        assert_eq!(
            after["mcp_servers"]["user"]["command"].as_str(),
            Some("unchanged")
        );
        assert_eq!(
            after["model_provider"].as_str(),
            Some(CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
        );
        for key in ["model", "model_catalog_json"] {
            let expected = before.get(key).and_then(Item::as_str);
            assert!(
                expected.is_some(),
                "expected compiled {key} in initial config"
            );
            assert_eq!(after.get(key).and_then(Item::as_str), expected);
        }
        assert!(after.get("model_context_window").is_none());
    }

    #[test]
    fn official_catalog_refresh_rejects_a_router_deactivated_before_projection() {
        let db = Database::memory().expect("memory db");
        db.save_provider("codex", &target("openai_chat"))
            .expect("save target");
        let first = Provider {
            id: "official-refresh-original-router".into(),
            ..router()
        };
        let replacement = Provider {
            id: "official-refresh-replacement-router".into(),
            ..router()
        };
        db.save_provider("codex", &first)
            .expect("save first router");
        db.save_provider("codex", &replacement)
            .expect("save replacement router");
        db.set_current_provider("codex", &first.id)
            .expect("activate first router");
        let selected_id = super::super::active_codex_router_id(&db)
            .expect("resolve active router")
            .expect("first router is active");
        assert_eq!(selected_id, first.id);

        db.set_current_provider("codex", &replacement.id)
            .expect("activate replacement router");

        let publications = crate::codex_config::codex_catalog_publication_count();
        let provider_reads = Database::codex_provider_list_read_count();
        let error = ensure_projection_after_official_catalog_refresh(
            &db,
            &selected_id,
            crate::codex_config::OfficialCatalogRefreshScope::ActiveRouter,
        )
        .expect_err("refresh must reject a Router deactivated after selection");

        assert!(error
            .to_string()
            .contains("codex_multirouter_projection_not_active"));
        assert!(matches!(error, AppError::Conflict(_)));
        assert_eq!(
            crate::codex_config::codex_catalog_publication_count(),
            publications
        );
        assert_eq!(Database::codex_provider_list_read_count(), provider_reads);
        assert!(read_projection_status(&db, &selected_id)
            .expect("read stored projection status")
            .is_none());
    }

    #[test]
    fn concurrent_projection_rebuilds_publish_in_database_order() {
        let db = Arc::new(Database::memory().expect("memory db"));
        save_fixture(&db, "openai_chat");
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let (second_entered_tx, second_entered_rx) = mpsc::channel();

        let first_db = db.clone();
        let first = std::thread::spawn(move || {
            ensure_mocked_projection_with_publisher(&first_db, "router", true, |artifact| {
                first_entered_tx
                    .send(artifact.dependency_fingerprint.clone())
                    .expect("signal first publisher");
                release_first_rx.recv().expect("release first publisher");
                Ok(ProjectionReadBack::verified(
                    artifact.dependency_fingerprint.clone(),
                ))
            })
        });

        let first_fingerprint = first_entered_rx.recv().expect("first publisher entered");
        db.save_provider("codex", &target("openai_responses"))
            .expect("update target");

        let second_db = db.clone();
        let second = std::thread::spawn(move || {
            ensure_mocked_projection_with_publisher(&second_db, "router", true, |artifact| {
                second_entered_tx
                    .send(artifact.dependency_fingerprint.clone())
                    .expect("signal second publisher");
                Ok(ProjectionReadBack::verified(
                    artifact.dependency_fingerprint.clone(),
                ))
            })
            .expect("second projection")
        });

        let second_published_before_first_released = second_entered_rx
            .recv_timeout(Duration::from_millis(150))
            .ok();
        release_first_tx.send(()).expect("release first publisher");
        let first_error = first
            .join()
            .expect("join first publisher")
            .expect_err("the stale first projection must be rejected");
        let second_status = second.join().expect("join second publisher");

        assert!(
            second_published_before_first_released.is_none(),
            "a newer projection must wait until the older publisher has completed"
        );
        assert!(
            first_error
                .to_string()
                .contains("Codex providers changed during MultiRouter projection"),
            "unexpected stale projection error: {first_error}"
        );
        assert_ne!(second_status.dependency_fingerprint, first_fingerprint);
        assert_eq!(
            read_projection_status(&db, "router")
                .expect("read projection status")
                .expect("projection status")
                .dependency_fingerprint,
            second_status.dependency_fingerprint
        );
    }

    #[test]
    fn projected_models_preserve_display_name_from_source_catalog() {
        let db = Database::memory().expect("memory db");
        let router = router();
        let mut target = Provider::with_id(
            "qwen".to_string(),
            "Qwen".to_string(),
            json!({
                "base_url": "https://qwen.example/v1",
                "modelCatalog": {"models": [{
                    "model": "qwen3.8",
                    "displayName": "Qwen 3.8",
                    "inputModalities": ["text"],
                    "contextWindow": 262144,
                    "reasoning": {
                        "schemaVersion": 2,
                        "supportStatus": "confirmed_supported",
                        "controlKind": "graded",
                        "supportedEfforts": ["low", "high"],
                        "defaultEffort": "high",
                        "disableAllowed": false,
                        "upstream": {"format": "string", "parameter": "reasoning_effort"}
                    },
                    "codexCache": {"cacheMode": "qwen_context_cache"},
                    "supportsParallelToolCalls": true,
                    "baseInstructions": "Use Qwen tools.",
                    "codexUltra": {
                        "enabled": true, "providerEffort": "high", "providerEffortSource": "user"
                    }
                }]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &target).expect("save target");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");
        assert_eq!(models[0]["displayName"].as_str(), Some("Qwen 3.8"));
        assert_eq!(models[0]["contextWindow"].as_u64(), Some(262_144));
        assert_eq!(models[0]["inputModalities"], json!(["text"]));
        assert_eq!(models[0]["reasoning"]["defaultEffort"], "high");
        assert_eq!(models[0]["codexCache"]["cacheMode"], "qwen_context_cache");
        assert_eq!(models[0]["supportsParallelToolCalls"], true);
        assert_eq!(models[0]["baseInstructions"], "Use Qwen tools.");
        assert_eq!(models[0]["codexUltra"]["providerEffort"], "high");
        assert_eq!(models[0]["codexUltra"]["providerEffortSource"], "user");
    }

    #[test]
    fn projected_aliases_preserve_legacy_input_modalities() {
        let db = Database::memory().expect("memory db");
        let mut router = router();
        router.settings_config["codexRouting"]["routes"][0]["aliases"] = json!({
            "nested-text-alias": "nested-model",
            "legacy-detail-alias": "legacy-detail-model",
            "legacy-vision-alias": "legacy-vision-model"
        });
        db.save_provider("codex", &router).expect("save router");

        let mut target = target("openai_chat");
        target.settings_config["modelCatalog"]["models"] = json!([
            {
                "model": "nested-model",
                "inputModalities": ["text", "image"],
                "capabilities": {"textOnly": true, "supportsImage": true}
            },
            {"model": "legacy-detail-model", "supports_image_detail_original": false},
            {"model": "legacy-vision-model", "supportsImageDetailOriginal": true}
        ]);
        db.save_provider("codex", &target).expect("save target");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");
        for (alias, modalities) in [
            ("nested-text-alias", json!(["text"])),
            ("legacy-detail-alias", json!(["text"])),
            ("legacy-vision-alias", json!(["text", "image"])),
        ] {
            let model = models
                .iter()
                .find(|model| model["model"] == alias)
                .expect("published alias");
            assert_eq!(model["inputModalities"], modalities, "{alias}");
        }
    }

    #[test]
    fn projected_models_keep_legacy_sublyx_ultra_overlay_consistent_with_reasoning() {
        let db = Database::memory().expect("memory db");
        let mut router = router();
        router.settings_config["codexRouting"]["defaultRouteId"] = json!("sublyx");
        router.settings_config["codexRouting"]["routes"][0]["id"] = json!("sublyx");
        router.settings_config["codexRouting"]["routes"][0]["targetProviderId"] = json!("sublyx");

        let mut target = Provider::with_id(
            "sublyx".to_string(),
            "Sublyx".to_string(),
            json!({
                "baseUrl": "https://api.sublyx.org/v1",
                "modelCatalog": {"models": [{
                    "model": "public-model",
                    "upstreamModel": "gpt-6.2-sol",
                    "reasoning": {
                        "schemaVersion": 2,
                        "supportStatus": "confirmed_supported",
                        "controlKind": "graded",
                        "supportedEfforts": ["low", "medium", "high", "xhigh"],
                        "defaultEffort": "xhigh",
                        "disableAllowed": false,
                        "upstream": {
                            "format": "reasoning_object",
                            "parameter": "reasoning.effort",
                            "effortMap": {
                                "low": "low",
                                "medium": "medium",
                                "high": "high",
                                "xhigh": "xhigh"
                            }
                        },
                        "source": "builtin",
                        "codexUltraOrchestration": {
                            "enabled": true,
                            "providerEffort": "xhigh"
                        }
                    },
                    "codexUltra": {"enabled": true, "providerEffort": "xhigh"}
                }]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &target).expect("save target");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let model = &artifact.projection_settings["modelCatalog"]["models"][0];
        assert_eq!(
            model["reasoning"]["codexUltraOrchestration"]["providerEffort"],
            "max"
        );
        assert_eq!(model["codexUltra"]["providerEffort"], "max");
    }

    #[test]
    fn projected_models_preserve_raw_reasoning_renderer_metadata() {
        let db = Database::memory().expect("memory db");
        let router = router();
        let mut target = Provider::with_id(
            "qwen".to_string(),
            "DeepSeek Responses".to_string(),
            json!({
                "config": "model_provider = \"deepseek\"\nmodel = \"deepseek-flash\"\n\n[model_providers.deepseek]\nbase_url = \"https://api.deepseek.com\"\nwire_api = \"responses\"\n",
                "modelCatalog": {"models": [{
                    "model": "deepseek-flash",
                    "displayName": "DeepSeek Flash",
                    "apiFormat": "openai_responses",
                    "reasoning": {
                        "schemaVersion": 2,
                        "supportStatus": "confirmed_supported",
                        "controlKind": "graded",
                        "supportedEfforts": ["low", "high", "max"],
                        "defaultEffort": "high",
                        "disableAllowed": false,
                        "upstream": {"format": "string", "parameter": "reasoning_effort"}
                    }
                }]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &target).expect("save target");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let models = artifact.projection_settings["modelCatalog"]["models"]
            .as_array()
            .expect("projected models");
        assert_eq!(
            models[0]["reasoningSummaryFormat"], "experimental",
            "raw reasoning format must survive the router projection"
        );
        assert_eq!(
            models[0]["defaultReasoningSummary"], "none",
            "raw-only models must keep the no-summary default"
        );
    }

    #[test]
    fn projection_does_not_publish_invalid_reasoning_diagnostics_as_capabilities() {
        let db = Database::memory().expect("memory db");
        let router = router();
        let target = Provider::with_id(
            "qwen".to_string(),
            "Malformed reasoning".to_string(),
            json!({
                "base_url": "https://qwen.example/v1",
                "modelCatalog": {"models": [{
                    "model": "broken-model",
                    "reasoning": {
                        "supportedEfforts": ["ultra"],
                        "defaultEffort": "ultra"
                    }
                }]}
            }),
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &target).expect("save target");

        let artifact = build_projection_artifact(&db, "router").expect("projection artifact");
        let model = &artifact.projection_settings["modelCatalog"]["models"][0];
        assert!(
            model.get("reasoning").is_none(),
            "invalid effort declarations must stay diagnostic-only"
        );
    }

    #[test]
    fn projection_owned_merge_keeps_effective_settings_and_carries_fingerprint() {
        let mut target = json!({
            "auth": {"type": "api_key"},
            "config": "model_provider = \"router\"",
            "modelCatalog": {"models": [{"model": "stale"}]},
            "customUserField": true
        });
        let projection = json!({
            "auth": {"type": "must-not-overwrite"},
            "modelCatalog": {"models": [{"model": "projected", "sortIndex": 0}]},
            "codexRoutingProjection": {"dependencyFingerprint": "fingerprint-v2"}
        });

        apply_projection_owned_settings(&mut target, &projection);

        assert_eq!(target["auth"]["type"], "api_key");
        assert_eq!(target["config"], "model_provider = \"router\"");
        assert_eq!(target["customUserField"], true);
        assert_eq!(target["modelCatalog"], projection["modelCatalog"]);
        assert_eq!(
            target["codexRoutingProjection"],
            projection["codexRoutingProjection"]
        );
    }
}
