use chrono::Utc;
use futures::{stream, StreamExt, TryStreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    str::FromStr,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tauri::{ipc::Channel, AppHandle, State};
use uuid::Uuid;

use crate::{
    app_config::AppType,
    codex_multirouter::projection::{CodexRoutingProjectionStatus, ProjectionState},
    codex_multirouter::protocol_capability::{
        provider_api_declared_transport, provider_api_transport_declaration_for_model,
        ProviderApiTransportDeclaration,
    },
    codex_multirouter::provider_set::{
        plan_codex_provider_set, plan_manual_codex_provider_set,
        requires_automatic_codex_protocol_probe, CodexProviderSetPlan, CodexProviderSetPreview,
        PreparedCodexProviderSetMutation,
    },
    database::CodexProviderSetSnapshot,
    protocol_compatibility::{
        compile_codex_router_probe_candidates, compile_provider_probe_candidates,
        run_protocol_compatibility_probe, run_protocol_compatibility_probe_with_reporter,
        ManualReasoningOverride, ProbeCandidate, ProbeReadiness, ProbeStageStatus, ProbeTargetKey,
        ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord, ProtocolProbeProgressEvent,
        ReasoningManualOverrideRecord, ReasoningProjection, ReasoningSemantic, TransportKind,
        PROBE_PROFILE_VERSION,
    },
    provider::{Provider, UniversalProvider},
    proxy::usage::{CostCalculator, TokenUsage, UsageLogger},
    services::ProviderService,
    store::AppState,
};

const VERIFIED_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
const UNVERIFIED_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;
const PROBE_MODEL_CONCURRENCY: usize = 3;
const OVERRIDE_PLAN_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanReasoningOverrideRequest {
    pub target: ProbeTargetKey,
    pub override_spec: ManualReasoningOverride,
    pub projection: ReasoningProjection,
    pub reason: String,
    pub expected_revision: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningOverridePlan {
    pub plan_token: String,
    pub target: ProbeTargetKey,
    pub expected_revision: i64,
    pub next_revision: i64,
    pub override_spec: ManualReasoningOverride,
    pub projection: ReasoningProjection,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyReasoningOverrideRequest {
    pub plan_token: String,
    pub expected_revision: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearReasoningOverrideRequest {
    pub target: ProbeTargetKey,
    pub expected_revision: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningCompatibilityInspection {
    pub target: ProbeTargetKey,
    pub profile: Option<ProtocolCompatibilityRecord>,
    pub manual_override: Option<ReasoningManualOverrideRecord>,
    pub effective_projection: ReasoningProjection,
    pub revision: i64,
}

#[derive(Clone)]
struct PendingReasoningOverridePlan {
    request: PlanReasoningOverrideRequest,
    expires_at: Instant,
}

static REASONING_OVERRIDE_PLANS: OnceLock<Mutex<HashMap<String, PendingReasoningOverridePlan>>> =
    OnceLock::new();

fn reasoning_override_plans() -> &'static Mutex<HashMap<String, PendingReasoningOverridePlan>> {
    REASONING_OVERRIDE_PLANS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolCompatibilityProbeRequest {
    pub provider_id: String,
    pub route_id: Option<String>,
    pub public_model: String,
    pub upstream_model: String,
    pub base_url: String,
    pub api_key: String,
    pub is_full_url: Option<bool>,
    pub configured_wire_api: Option<String>,
    pub authentication_kind: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderProtocolPreflightOutcome {
    pub provider: Provider,
    pub adaptation_preview: crate::commands::provider::CodexProviderAdaptationView,
    pub records: Vec<ProtocolCompatibilityRecord>,
    pub observations: Vec<ProtocolCompatibilityRecord>,
    pub receipt_ids: Vec<String>,
    pub receipt_models: BTreeMap<String, String>,
    pub protocol_applied: bool,
    pub probe_usage: CodexProtocolProbeUsageSummary,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProtocolProbeUsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub reported_responses: usize,
    pub successful_responses: usize,
    pub estimated_cost_usd: Option<String>,
    pub priced_models: Vec<String>,
    pub unpriced_models: Vec<String>,
}

fn configured_probe_cost_multiplier(
    state: &AppState,
    draft_provider: &Provider,
    provider_id: &str,
    default_multiplier: Decimal,
) -> Decimal {
    let provider = if draft_provider.id == provider_id {
        Some(draft_provider.clone())
    } else {
        state
            .db
            .get_provider_by_id(provider_id, AppType::Codex.as_str())
            .ok()
            .flatten()
    };
    provider
        .as_ref()
        .and_then(|provider| provider.meta.as_ref())
        .and_then(|meta| meta.cost_multiplier.as_deref())
        .and_then(|value| Decimal::from_str(value.trim()).ok())
        .filter(|value| *value >= Decimal::ZERO)
        .unwrap_or(default_multiplier)
}

async fn summarize_protocol_probe_usage(
    state: &AppState,
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
) -> CodexProtocolProbeUsageSummary {
    let default_multiplier = crate::commands::run_state_blocking(state, |state| {
        let value = tauri::async_runtime::block_on(
            state
                .db
                .get_default_cost_multiplier(AppType::Codex.as_str()),
        )
        .ok();
        Ok(value
            .as_deref()
            .and_then(|value| Decimal::from_str(value.trim()).ok())
            .filter(|value| *value >= Decimal::ZERO)
            .unwrap_or(Decimal::ONE))
    })
    .await
    .unwrap_or(Decimal::ONE);
    let state = state.clone();
    let provider = provider.clone();
    let records = records.to_vec();
    crate::commands::run_state_blocking(&state, move |state| {
        Ok(summarize_protocol_probe_usage_blocking(
            state,
            &provider,
            &records,
            default_multiplier,
        ))
    })
    .await
    .unwrap_or_default()
}

fn summarize_protocol_probe_usage_blocking(
    state: &AppState,
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
    default_multiplier: Decimal,
) -> CodexProtocolProbeUsageSummary {
    let logger = UsageLogger::new(state.db.as_ref());
    let mut summary = CodexProtocolProbeUsageSummary::default();
    let mut total_cost = Decimal::ZERO;
    let mut priced_models = BTreeSet::new();
    let mut unpriced_models = BTreeSet::new();
    let mut has_priced_usage = false;

    for record in records {
        let mut model_usage = TokenUsage::default();
        for branch in &record.result.branches {
            for evidence in branch.evidence() {
                summary.successful_responses += 1;
                let Some(usage) = evidence.usage.as_ref() else {
                    continue;
                };
                summary.reported_responses += 1;
                summary.input_tokens += u64::from(usage.input_tokens);
                summary.output_tokens += u64::from(usage.output_tokens);
                summary.cache_read_tokens += u64::from(usage.cache_read_tokens);
                summary.cache_creation_tokens += u64::from(usage.cache_creation_tokens);
                summary.total_tokens += u64::from(usage.total_tokens);
                model_usage.input_tokens =
                    model_usage.input_tokens.saturating_add(usage.input_tokens);
                model_usage.output_tokens = model_usage
                    .output_tokens
                    .saturating_add(usage.output_tokens);
                model_usage.cache_read_tokens = model_usage
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                model_usage.cache_creation_tokens = model_usage
                    .cache_creation_tokens
                    .saturating_add(usage.cache_creation_tokens);
            }
        }
        if !model_usage.has_billable_tokens() {
            continue;
        }

        let pricing_model = [&record.target.upstream_model, &record.target.public_model]
            .into_iter()
            .find_map(|model| {
                logger
                    .get_model_pricing(model)
                    .ok()
                    .flatten()
                    .map(|pricing| (model.to_string(), pricing))
            });
        if let Some((model, pricing)) = pricing_model {
            let multiplier = configured_probe_cost_multiplier(
                state,
                provider,
                &record.target.provider_id,
                default_multiplier,
            );
            let cost = CostCalculator::calculate_for_app(
                AppType::Codex.as_str(),
                &model_usage,
                &pricing,
                multiplier,
            );
            total_cost += cost.total_cost;
            has_priced_usage = true;
            priced_models.insert(model);
        } else {
            unpriced_models.insert(record.target.upstream_model.clone());
        }
    }

    summary.estimated_cost_usd = has_priced_usage.then(|| total_cost.normalize().to_string());
    summary.priced_models = priced_models.into_iter().collect();
    summary.unpriced_models = unpriced_models.into_iter().collect();
    summary
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderProtocolSaveOutcome {
    pub provider: Provider,
    pub record: Option<ProtocolCompatibilityRecord>,
    pub protocol_applied: bool,
    pub probe_error: Option<String>,
    pub saved: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexProtocolProbeScope {
    #[default]
    AutomaticModels,
    AllEnabledModels,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareCodexProviderSetRequest {
    pub provider: Provider,
    pub receipt_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexProviderSetCommitIntent {
    AcceptAuto,
    ConfirmManual,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitCodexProviderSetRequest {
    pub provider: Provider,
    pub receipt_ids: Vec<String>,
    pub digest: String,
    pub intent: CodexProviderSetCommitIntent,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderSetCommitOutcome {
    pub preview: CodexProviderSetPreview,
    pub snapshot: crate::commands::provider::CodexProviderEditorSnapshot,
    pub projections: Vec<crate::codex_multirouter::projection::CodexRoutingProjectionStatus>,
    pub status: CodexProviderSetCommitStatus,
    pub projection_error_code: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderSetBatchSourceRequest {
    pub provider: Provider,
    pub receipt_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareCodexProviderSetBatchRequest {
    pub sources: Vec<CodexProviderSetBatchSourceRequest>,
    pub router: Provider,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderSetBatchPreview {
    pub digest: String,
    pub source_previews: Vec<CodexProviderSetPreview>,
    pub router_provider_id: String,
    pub blocked: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitCodexProviderSetBatchRequest {
    pub sources: Vec<CodexProviderSetBatchSourceRequest>,
    pub router: Provider,
    pub digest: String,
    pub intent: CodexProviderSetCommitIntent,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexProviderSetBatchCommitOutcome {
    pub preview: CodexProviderSetBatchPreview,
    pub router: Provider,
    pub editor_router: Provider,
    pub source_snapshots: Vec<crate::commands::provider::CodexProviderEditorSnapshot>,
    pub projections: Vec<crate::codex_multirouter::projection::CodexRoutingProjectionStatus>,
    pub status: CodexProviderSetCommitStatus,
    pub projection_error_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexProviderSetCommitStatus {
    Committed,
    CommittedWithProjectionError,
}

fn classify_codex_provider_set_projection_commit(
    result: Result<
        crate::codex_multirouter::mutation::CodexProviderMutationOutcome,
        crate::error::AppError,
    >,
) -> (
    Vec<CodexRoutingProjectionStatus>,
    CodexProviderSetCommitStatus,
    Option<String>,
) {
    match result {
        Ok(outcome)
            if outcome
                .projections
                .iter()
                .all(|projection| projection.state == ProjectionState::Ready) =>
        {
            (
                outcome.projections,
                CodexProviderSetCommitStatus::Committed,
                None,
            )
        }
        Ok(outcome) => {
            log::warn!("Codex Provider Set committed; live projection is pending and will retry");
            (
                outcome.projections,
                CodexProviderSetCommitStatus::CommittedWithProjectionError,
                Some("codex_provider_set_live_projection_failed".to_string()),
            )
        }
        Err(error) => {
            log::warn!("Codex Provider Set committed; live projection will retry: {error}");
            (
                Vec::new(),
                CodexProviderSetCommitStatus::CommittedWithProjectionError,
                Some("codex_provider_set_live_projection_failed".to_string()),
            )
        }
    }
}

#[tauri::command]
pub async fn prepare_codex_provider_set_batch(
    app_handle: AppHandle,
    request: PrepareCodexProviderSetBatchRequest,
) -> Result<CodexProviderSetBatchPreview, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        prepare_codex_provider_set_batch_internal(state, request, Utc::now().timestamp())
            .map(|(_, preview)| preview)
    })
    .await
}

#[tauri::command]
pub async fn commit_codex_provider_set_batch(
    app_handle: AppHandle,
    request: CommitCodexProviderSetBatchRequest,
) -> Result<CodexProviderSetBatchCommitOutcome, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        commit_codex_provider_set_batch_with_publisher_and_sync(
            state,
            request,
            |artifact| {
                crate::codex_config::publish_codex_multirouter_projection_for_database(
                    state.db.as_ref(),
                    artifact,
                )
                .map_err(|error| error.to_string())
            },
            |outcome| sync_current_provider_after_codex_provider_set_batch_commit(state, outcome),
        )
    })
    .await
}

fn prepare_codex_provider_set_batch_internal(
    state: &AppState,
    request: PrepareCodexProviderSetBatchRequest,
    now: i64,
) -> Result<
    (
        crate::codex_multirouter::mutation::PreparedCodexProviderSetBatchCommit,
        CodexProviderSetBatchPreview,
    ),
    String,
> {
    if request.sources.is_empty() {
        return Err("codex_provider_set_batch_sources_required".to_string());
    }
    let mut source_ids = std::collections::HashSet::new();
    let mut sources = Vec::with_capacity(request.sources.len());
    for source in request.sources {
        let provider =
            ProviderService::prepare_provider_for_mutation(state, &AppType::Codex, source.provider)
                .map_err(|error| error.to_string())?;
        if !source_ids.insert(provider.id.clone()) {
            return Err("codex_provider_set_batch_duplicate_source".to_string());
        }
        let records = if provider.uses_fixed_codex_responses_transport()
            || (provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides())
        {
            Vec::new()
        } else {
            if source.receipt_ids.is_empty()
                && !provider.uses_manual_codex_protocol()
                && requires_automatic_codex_protocol_probe(&provider)
                    .map_err(|error| error.to_string())?
            {
                return Err("codex_provider_set_probe_required".to_string());
            }
            let records = if source.receipt_ids.is_empty() {
                Vec::new()
            } else {
                let (records, _) =
                    load_codex_provider_set_probe_receipts(state, &source.receipt_ids)?;
                validate_codex_provider_set_probe_records(&provider, &records)?;
                records
            };
            merge_saved_provider_protocol_records(state, &provider, &records, now)?
        };
        sources.push((provider, records));
    }
    let router = ProviderService::prepare_codex_batch_router_for_mutation(state, request.router)
        .map_err(|error| error.to_string())?;
    let prepared = crate::codex_multirouter::mutation::prepare_codex_provider_set_batch_commit(
        state.db.as_ref(),
        sources,
        router,
        now,
    )
    .map_err(|error| error.to_string())?;
    let digest_material = json!({
        "sourcePreviews": prepared.source_previews,
        "routerProviderId": prepared.router.id,
        "codexRouting": prepared.router.settings_config.get("codexRouting"),
        "projectionRouterIds": prepared.projection_router_ids,
        "currentProvider": state.db.get_current_provider(AppType::Codex.as_str()).map_err(|error| error.to_string())?,
    });
    let digest_bytes = serde_json::to_vec(&digest_material).map_err(|error| error.to_string())?;
    let digest = Sha256::digest(digest_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let preview = CodexProviderSetBatchPreview {
        digest,
        source_previews: prepared.source_previews.clone(),
        router_provider_id: prepared.router.id.clone(),
        blocked: prepared.blocked,
    };
    Ok((prepared, preview))
}

fn commit_codex_provider_set_batch_internal_with_publisher<F>(
    state: &AppState,
    request: CommitCodexProviderSetBatchRequest,
    now: i64,
    publish: F,
) -> Result<CodexProviderSetBatchCommitOutcome, String>
where
    F: FnMut(
        &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
    ) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, String>,
{
    let _commit = state.lock_codex_provider_set_commit();
    let _switch_guard = ProviderService::lock_codex_provider_switch(state);
    let receipt_ids = request
        .sources
        .iter()
        .flat_map(|source| source.receipt_ids.iter().cloned())
        .collect::<Vec<_>>();
    let source_providers = request
        .sources
        .iter()
        .map(|source| source.provider.clone())
        .collect::<Vec<_>>();
    let receipt_claim = state.claim_codex_provider_set_probe_receipts(&receipt_ids)?;
    let (prepared, preview) = prepare_codex_provider_set_batch_internal(
        state,
        PrepareCodexProviderSetBatchRequest {
            sources: request.sources,
            router: request.router,
        },
        now,
    )?;
    if preview.digest != request.digest {
        return Err("codex_provider_set_dependency_changed".to_string());
    }
    if preview.blocked {
        return Err("codex_provider_set_batch_blocked".to_string());
    }
    if request.intent != CodexProviderSetCommitIntent::AcceptAuto {
        return Err("codex_provider_set_batch_intent_required".to_string());
    }

    let router = prepared.router.clone();
    let editor_router = prepared.editor_router.clone();
    let projection_router_ids = prepared.projection_router_ids.clone();
    let bundles = receipt_claim.bundles();
    let mut observations = Vec::new();
    for source in source_providers {
        let source = ProviderService::prepare_provider_for_mutation(state, &AppType::Codex, source)
            .map_err(|error| error.to_string())?;
        let source_bundles = bundles
            .iter()
            .filter(|bundle| bundle.record.target.provider_id == source.id)
            .collect::<Vec<_>>();
        if source_bundles.is_empty() {
            continue;
        }
        let source_records = source_bundles
            .iter()
            .map(|bundle| bundle.record.clone())
            .collect::<Vec<_>>();
        let source_observations = source_bundles
            .iter()
            .flat_map(|bundle| bundle.observations.iter().cloned())
            .collect::<Vec<_>>();
        let (_, reconciled) = ProviderService::merge_saved_codex_protocol_state(
            state,
            &source,
            &source_records,
            &source_observations,
            now,
        )
        .map_err(|error| error.to_string())?;
        observations.extend(reconciled);
    }
    let mut transaction = prepared
        .transaction
        .ok_or_else(|| "codex_provider_set_batch_blocked".to_string())?;
    transaction.observations = observations;
    state
        .db
        .apply_provider_set_database_transaction(transaction)
        .map_err(|error| error.to_string())?;
    receipt_claim.consume_after_database_commit();
    let (projections, status, projection_error_code) =
        classify_codex_provider_set_projection_commit(
            crate::codex_multirouter::mutation::finalize_codex_provider_set_projections_with_publisher(
                state.db.as_ref(),
                projection_router_ids,
                None,
                publish,
            ),
        );
    let source_snapshots = preview
        .source_previews
        .iter()
        .map(|source| {
            crate::commands::provider::get_codex_provider_editor_snapshot_internal(
                state,
                &source.source_provider_id,
                now,
            )
            .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CodexProviderSetBatchCommitOutcome {
        preview,
        router,
        editor_router,
        source_snapshots,
        projections,
        status,
        projection_error_code,
    })
}

#[tauri::command]
pub async fn prepare_codex_provider_set(
    app_handle: AppHandle,
    request: PrepareCodexProviderSetRequest,
) -> Result<CodexProviderSetPreview, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        prepare_codex_provider_set_internal(state, request, chrono::Utc::now().timestamp())
    })
    .await
}

fn commit_codex_provider_set_batch_with_publisher_and_sync<F>(
    state: &AppState,
    request: CommitCodexProviderSetBatchRequest,
    publish: F,
    sync: impl FnOnce(&mut CodexProviderSetBatchCommitOutcome) -> Result<(), String>,
) -> Result<CodexProviderSetBatchCommitOutcome, String>
where
    F: FnMut(
        &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
    ) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, String>,
{
    let mut outcome = commit_codex_provider_set_batch_internal_with_publisher(
        state,
        request,
        Utc::now().timestamp(),
        publish,
    )?;
    sync(&mut outcome)?;
    Ok(outcome)
}

#[tauri::command]
pub async fn commit_codex_provider_set(
    app_handle: AppHandle,
    request: CommitCodexProviderSetRequest,
) -> Result<CodexProviderSetCommitOutcome, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        commit_codex_provider_set_with_publisher_and_sync(
            state,
            request,
            |artifact| {
                crate::codex_config::publish_codex_multirouter_projection_for_database(
                    state.db.as_ref(),
                    artifact,
                )
                .map_err(|error| error.to_string())
            },
            |outcome| sync_current_provider_after_codex_provider_set_commit(state, outcome),
        )
    })
    .await
}

fn commit_codex_provider_set_with_publisher_and_sync<F>(
    state: &AppState,
    request: CommitCodexProviderSetRequest,
    publish: F,
    sync: impl FnOnce(&mut CodexProviderSetCommitOutcome) -> Result<(), String>,
) -> Result<CodexProviderSetCommitOutcome, String>
where
    F: FnMut(
        &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
    ) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, String>,
{
    let _commit = state.lock_codex_provider_set_commit();
    let _switch_guard = ProviderService::lock_codex_provider_switch(state);
    let mut outcome = commit_codex_provider_set_internal_with_publisher(
        state,
        request,
        Utc::now().timestamp(),
        publish,
    )?;
    sync(&mut outcome)?;
    Ok(outcome)
}

fn sync_current_provider_after_codex_provider_set_commit(
    state: &AppState,
    outcome: &mut CodexProviderSetCommitOutcome,
) -> Result<(), String> {
    let sync_live = matches!(outcome.preview.plan, CodexProviderSetPlan::Single { .. });
    sync_current_provider_after_codex_provider_set_commit_for_sources(
        state,
        std::iter::once(outcome.preview.source_provider_id.as_str()),
        sync_live,
        &mut outcome.status,
        &mut outcome.projection_error_code,
    )
}

fn sync_current_provider_after_codex_provider_set_batch_commit(
    state: &AppState,
    outcome: &mut CodexProviderSetBatchCommitOutcome,
) -> Result<(), String> {
    sync_current_provider_after_codex_provider_set_commit_for_sources(
        state,
        outcome
            .preview
            .source_previews
            .iter()
            .map(|preview| preview.source_provider_id.as_str()),
        true,
        &mut outcome.status,
        &mut outcome.projection_error_code,
    )
}

fn sync_current_provider_after_codex_provider_set_commit_for_sources<'a>(
    state: &AppState,
    source_provider_ids: impl IntoIterator<Item = &'a str>,
    sync_live: bool,
    status: &mut CodexProviderSetCommitStatus,
    projection_error_code: &mut Option<String>,
) -> Result<(), String> {
    let current_provider = state
        .db
        .get_current_provider(AppType::Codex.as_str())
        .map_err(|error| error.to_string())?;
    let Some(current_provider) = current_provider else {
        return Ok(());
    };
    if !source_provider_ids
        .into_iter()
        .any(|source_id| source_id == current_provider.as_str())
    {
        return Ok(());
    }

    let local_result =
        crate::settings::set_current_provider(&AppType::Codex, Some(&current_provider));
    let live_result = if sync_live {
        ProviderService::sync_current_codex_provider_after_switch_lock(state)
    } else {
        Ok(())
    };
    if local_result.is_err() || live_result.is_err() {
        *status = CodexProviderSetCommitStatus::CommittedWithProjectionError;
        *projection_error_code = Some("codex_provider_set_live_projection_failed".to_string());
    }
    Ok(())
}

pub(crate) fn prepare_codex_provider_set_internal(
    state: &AppState,
    request: PrepareCodexProviderSetRequest,
    now: i64,
) -> Result<CodexProviderSetPreview, String> {
    let snapshot = state
        .db
        .read_codex_provider_set_snapshot()
        .map_err(|error| error.to_string())?;
    let (records, _) = load_codex_provider_set_probe_receipts(state, &request.receipt_ids)?;
    let (prepared, _) =
        prepare_codex_provider_set_plan(state, request.provider, &snapshot, &records, None, now)?;
    Ok(prepared.preview)
}

pub(crate) fn prepare_codex_provider_set_plan(
    state: &AppState,
    provider: Provider,
    snapshot: &CodexProviderSetSnapshot,
    records: &[ProtocolCompatibilityRecord],
    observations: Option<&[ProtocolCompatibilityRecord]>,
    now: i64,
) -> Result<
    (
        PreparedCodexProviderSetMutation,
        Vec<ProtocolCompatibilityRecord>,
    ),
    String,
> {
    let provider = ProviderService::prepare_provider_for_mutation(state, &AppType::Codex, provider)
        .map_err(|error| error.to_string())?;
    let is_manual = provider.uses_manual_codex_protocol();
    if records.is_empty() {
        if !is_manual
            && requires_automatic_codex_protocol_probe(&provider)
                .map_err(|error| error.to_string())?
        {
            return Err("codex_provider_set_probe_required".to_string());
        }
    } else {
        validate_codex_provider_set_probe_records(&provider, records)?;
    }
    let (records, observations) = match observations {
        Some(observations) => ProviderService::merge_saved_codex_protocol_state_with_graph(
            state,
            &provider,
            records,
            observations,
            Some(&snapshot.providers),
            now,
        )
        .map_err(|error| error.to_string())?,
        None => (
            merge_saved_provider_protocol_records_with_graph(
                state,
                &provider,
                records,
                Some(&snapshot.providers),
                now,
            )?,
            Vec::new(),
        ),
    };
    let prepared = if is_manual && !provider.has_codex_protocol_overrides() {
        let transport = manual_codex_provider_transport(&provider)?;
        plan_manual_codex_provider_set(&provider, transport, &snapshot.providers, now)
    } else {
        plan_codex_provider_set(&provider, &records, &snapshot.providers, now)
    }
    .map_err(|error| error.to_string())?;
    Ok((prepared, observations))
}

fn commit_codex_provider_set_internal_with_publisher<F>(
    state: &AppState,
    request: CommitCodexProviderSetRequest,
    now: i64,
    publish: F,
) -> Result<CodexProviderSetCommitOutcome, String>
where
    F: FnMut(
        &crate::codex_multirouter::projection::CodexRoutingProjectionArtifact,
    ) -> Result<crate::codex_multirouter::projection::ProjectionReadBack, String>,
{
    let receipt_claim = state.claim_codex_provider_set_probe_receipts(&request.receipt_ids)?;
    let (claimed_records, observations) =
        protocol_state_from_provider_set_receipt_bundles(receipt_claim.bundles());
    let snapshot = state
        .db
        .read_codex_provider_set_snapshot()
        .map_err(|error| error.to_string())?;
    let (prepared, observations) = prepare_codex_provider_set_plan(
        state,
        request.provider,
        &snapshot,
        &claimed_records,
        Some(&observations),
        now,
    )?;
    let is_manual = prepared.source_draft().uses_manual_codex_protocol();
    if prepared.preview.digest != request.digest {
        return Err("codex_provider_set_dependency_changed".to_string());
    }
    match (is_manual, &prepared.preview.plan, request.intent) {
        (
            true,
            CodexProviderSetPlan::Single { .. } | CodexProviderSetPlan::Split { .. },
            CodexProviderSetCommitIntent::ConfirmManual,
        ) => {}
        (true, _, _) => return Err("codex_provider_set_manual_intent_required".to_string()),
        (false, CodexProviderSetPlan::Single { .. }, CodexProviderSetCommitIntent::AcceptAuto)
        | (false, CodexProviderSetPlan::Split { .. }, CodexProviderSetCommitIntent::AcceptAuto) => {
        }
        (false, CodexProviderSetPlan::Single { .. } | CodexProviderSetPlan::Split { .. }, _) => {
            return Err("codex_provider_set_auto_intent_required".to_string())
        }
        (false, CodexProviderSetPlan::Blocked { .. }, _) => {
            return Err("codex_provider_set_model_blocked".to_string())
        }
    }
    let preview = prepared.preview.clone();
    let mut commit =
        crate::codex_multirouter::mutation::prepare_codex_provider_set_commit_from_snapshot(
            &snapshot, prepared,
        )
        .map_err(|error| error.to_string())?;
    commit.transaction.observations = observations;
    state
        .db
        .apply_provider_set_database_transaction_with_snapshot(
            commit.transaction,
            None,
            Some(&snapshot),
        )
        .map_err(|error| error.to_string())?;
    receipt_claim.consume_after_database_commit();
    let (projections, status, projection_error_code) =
        classify_codex_provider_set_projection_commit(
            crate::codex_multirouter::mutation::finalize_codex_provider_set_projections_with_publisher(
                state.db.as_ref(),
                commit.projection_router_ids,
                None,
                publish,
            ),
        );
    let snapshot = crate::commands::provider::get_codex_provider_editor_snapshot_internal(
        state,
        &preview.source_provider_id,
        now,
    )
    .map_err(|error| error.to_string())?;
    Ok(CodexProviderSetCommitOutcome {
        preview,
        snapshot,
        projections,
        status,
        projection_error_code,
    })
}

fn manual_codex_provider_transport(provider: &Provider) -> Result<TransportKind, String> {
    let api_format = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(Value::as_str)
        });
    match api_format {
        Some("openai_responses") => Ok(TransportKind::OpenAiResponses),
        Some("openai_chat") => Ok(TransportKind::OpenAiChat),
        _ => Err("codex_provider_set_manual_intent_required".to_string()),
    }
}

fn validate_codex_provider_set_probe_records(
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
) -> Result<(), String> {
    let candidates = compile_provider_probe_candidates(provider)?;
    for record in records {
        let matches = candidates
            .iter()
            .filter(|candidate| {
                candidate.public_model == record.target.public_model
                    && candidate.upstream_model == record.target.upstream_model
            })
            .collect::<Vec<_>>();
        let [candidate] = matches.as_slice() else {
            return Err("codex_provider_set_probe_target_mismatch".to_string());
        };
        let expected = candidate.target_key(record.target.transport)?;
        if expected != record.target {
            return Err("codex_provider_set_probe_target_mismatch".to_string());
        }
    }
    Ok(())
}

pub(crate) fn load_codex_provider_set_probe_receipts(
    state: &AppState,
    receipt_ids: &[String],
) -> Result<
    (
        Vec<ProtocolCompatibilityRecord>,
        Vec<ProtocolCompatibilityRecord>,
    ),
    String,
> {
    let bundles = state.get_codex_provider_set_probe_receipts(receipt_ids)?;
    Ok(protocol_state_from_provider_set_receipt_bundles(&bundles))
}

pub(crate) fn protocol_state_from_provider_set_receipt_bundles(
    bundles: &[crate::store::CodexProviderSetProbeReceiptBundle],
) -> (
    Vec<ProtocolCompatibilityRecord>,
    Vec<ProtocolCompatibilityRecord>,
) {
    let mut records = Vec::with_capacity(bundles.len());
    let mut observations = Vec::with_capacity(bundles.len() * 2);
    for bundle in bundles {
        records.push(bundle.record.clone());
        observations.extend(bundle.observations.clone());
    }
    (records, observations)
}

#[tauri::command]
pub async fn probe_codex_protocol_compatibility(
    state: State<'_, AppState>,
    request: ProtocolCompatibilityProbeRequest,
) -> Result<ProtocolCompatibilityRecord, String> {
    let provider_id = required("providerId", &request.provider_id)?;
    let public_model = required("publicModel", &request.public_model)?;
    let upstream_model = required("upstreamModel", &request.upstream_model)?;
    let base_url = required("baseUrl", &request.base_url)?;
    let api_key = required("apiKey", &request.api_key)?;
    let configured_hint = parse_transport_hint(request.configured_wire_api.as_deref());
    let authentication_kind = request
        .authentication_kind
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("bearer");
    let is_full_url = request.is_full_url.unwrap_or(false);

    let candidate = ProbeCandidate::new(
        Some(provider_id),
        request.route_id.as_deref(),
        public_model,
        upstream_model,
        configured_hint,
        base_url,
        authentication_kind,
    )
    .map_err(|_| "baseUrl is not a valid absolute URL".to_string())?
    .with_full_url(is_full_url)
    .with_bearer_token(api_key)
    .map_err(|_| "apiKey cannot be represented as an HTTP authorization header".to_string())?;

    run_candidate_and_persist(state.inner(), candidate).await
}

#[tauri::command]
pub async fn preflight_codex_provider_protocol_compatibility(
    state: State<'_, AppState>,
    provider: Provider,
    on_event: Channel<ProtocolProbeProgressEvent>,
    scope: Option<CodexProtocolProbeScope>,
) -> Result<CodexProviderProtocolPreflightOutcome, String> {
    let state = state.inner().clone();
    run_provider_preflight(&state, provider, scope.unwrap_or_default(), move |event| {
        let _ = on_event.send(event);
    })
    .await
}

/// Restore persisted evidence without sending requests or extending its lifetime.
#[tauri::command]
pub async fn restore_codex_provider_protocol_evidence(
    state: State<'_, AppState>,
    provider: Provider,
) -> Result<Option<CodexProviderProtocolPreflightOutcome>, String> {
    let now = Utc::now().timestamp();
    crate::commands::run_state_blocking(state.inner(), move |state| {
        restore_provider_protocol_evidence(state, provider, now)
    })
    .await
}

fn restore_provider_protocol_evidence(
    state: &AppState,
    provider: Provider,
    now: i64,
) -> Result<Option<CodexProviderProtocolPreflightOutcome>, String> {
    let Some(mut outcome) = collect_saved_provider_protocol_evidence(state, provider, now)? else {
        return Ok(None);
    };
    let (receipt_ids, receipt_models) =
        remember_restored_candidate_receipts(state, &outcome.records, &outcome.observations)?;
    outcome.receipt_ids = receipt_ids;
    outcome.receipt_models = receipt_models;
    Ok(Some(outcome))
}

/// Read-only evidence reuse for ordinary metadata updates. Never grants a new
/// paid-probe authorization or extends the lifetime of a stored observation.
pub(crate) fn collect_saved_provider_protocol_evidence(
    state: &AppState,
    provider: Provider,
    now: i64,
) -> Result<Option<CodexProviderProtocolPreflightOutcome>, String> {
    let providers = state
        .db
        .get_all_providers("codex")
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let Some(evidence) =
        read_saved_provider_protocol_evidence(state, &provider, Some(&providers), now)?
    else {
        return Ok(None);
    };
    let adaptation_preview = crate::commands::provider::build_codex_provider_adaptation_preview(
        &provider,
        &evidence.records,
        &evidence.observations,
        &providers,
        now,
    )
    .map_err(|error| error.to_string())?;
    Ok(Some(CodexProviderProtocolPreflightOutcome {
        provider,
        adaptation_preview,
        records: evidence.records,
        observations: evidence.observations,
        receipt_ids: Vec::new(),
        receipt_models: BTreeMap::new(),
        protocol_applied: false,
        probe_usage: CodexProtocolProbeUsageSummary::default(),
    }))
}

pub(crate) struct SavedProviderProtocolEvidence {
    pub records: Vec<ProtocolCompatibilityRecord>,
    pub observations: Vec<ProtocolCompatibilityRecord>,
}

pub(crate) fn read_saved_provider_protocol_evidence(
    state: &AppState,
    provider: &Provider,
    providers: Option<&HashMap<String, Provider>>,
    now: i64,
) -> Result<Option<SavedProviderProtocolEvidence>, String> {
    // This endpoint restores source evidence, never an arbitrary router graph.
    if provider.settings_config.get("codexRouting").is_some()
        || provider.uses_fixed_codex_responses_transport()
        || (provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides())
    {
        return Ok(None);
    }
    let candidates = compile_provider_probe_candidates(provider)?
        .into_iter()
        .filter(|candidate| {
            crate::codex_multirouter::provider_set::codex_model_follows_automatic_protocol(
                provider,
                &candidate.public_model,
            )
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Ok(None);
    }
    let has_declaration = candidates.iter().any(|candidate| {
        provider_api_declared_transport(provider, &candidate.public_model).is_some()
    });
    let loaded_providers;
    let providers = match providers {
        Some(providers) => providers,
        None => {
            loaded_providers = state
                .db
                .get_all_providers("codex")
                .map_err(|error| error.to_string())?
                .into_iter()
                .collect();
            &loaded_providers
        }
    };
    // Persisted split profiles belong to owned leaves, while original observations
    // belong to the logical source. Rebind only within a validated Provider Set.
    let mut related_ids = vec![provider.id.clone()];
    if let Some(facade) = providers.get(&provider.id).filter(|persisted| {
        crate::codex_multirouter::provider_set::is_codex_provider_set_facade(persisted)
    }) {
        crate::codex_multirouter::provider_set::restore_logical_codex_provider(facade, providers)
            .map_err(|error| error.to_string())?;
        for field in ["responsesProviderId", "chatProviderId"] {
            if let Some(id) = facade.settings_config["codexProtocolSet"][field].as_str() {
                related_ids.push(id.to_string());
            }
        }
    }
    let mut profiles = Vec::new();
    let mut stored = Vec::new();
    for id in related_ids {
        profiles.extend(
            state
                .db
                .list_protocol_compatibility_profiles(&id)
                .map_err(|error| error.to_string())?,
        );
        stored.extend(
            state
                .db
                .list_protocol_probe_observations(&id)
                .map_err(|error| error.to_string())?,
        );
    }
    let mut records = Vec::new();
    let mut observations = Vec::new();
    for candidate in &candidates {
        let mut matching = Vec::new();
        for transport in [TransportKind::OpenAiResponses, TransportKind::OpenAiChat] {
            let target = target_for_candidate(candidate, transport)?;
            for profile in &profiles {
                let mut rebound = profile.clone();
                rebound.target.provider_id = target.provider_id.clone();
                rebound.target.route_id = target.route_id.clone();
                if rebound.target == target
                    && rebound.probe_version == PROBE_PROFILE_VERSION
                    && rebound.expires_at >= now
                {
                    matching.push(rebound);
                }
            }
        }
        let Some(record) = matching.into_iter().max_by_key(|record| record.tested_at) else {
            continue;
        };
        let mut paired_observations = Vec::new();
        for transport in [TransportKind::OpenAiResponses, TransportKind::OpenAiChat] {
            let target = target_for_candidate(candidate, transport)?;
            let Some(observation) = stored
                .iter()
                .cloned()
                .map(|mut observation| {
                    observation.target.provider_id = target.provider_id.clone();
                    observation.target.route_id = target.route_id.clone();
                    observation
                })
                .find(|observation| {
                    observation.target == target
                        && observation.tested_at == record.tested_at
                        && observation.probe_version == record.probe_version
                })
            else {
                paired_observations.clear();
                break;
            };
            paired_observations.push(observation);
        }
        observations.extend(paired_observations);
        records.push(record);
    }
    let live_bundles = state.list_live_codex_provider_set_probe_receipts()?;
    for active in active_failed_provider_protocol_records(&candidates, &live_bundles, now)? {
        let active_order = state.codex_provider_set_probe_record_order(&active)?;
        let saved_orders = records
            .iter()
            .filter(|record| {
                record.target.public_model == active.target.public_model
                    && record.target.upstream_model == active.target.upstream_model
            })
            .map(|record| state.codex_provider_set_probe_record_order(record))
            .collect::<Result<Vec<_>, _>>()?;
        if saved_orders.into_iter().any(|order| order > active_order) {
            continue;
        }
        records.retain(|record| {
            record.target.public_model != active.target.public_model
                || record.target.upstream_model != active.target.upstream_model
        });
        observations.retain(|observation| {
            observation.target.public_model != active.target.public_model
                || observation.target.upstream_model != active.target.upstream_model
        });
        if let Some(bundle) = live_bundles
            .iter()
            .rev()
            .find(|bundle| bundle.record == active)
        {
            observations.extend(bundle.observations.clone());
        }
        records.push(active);
    }
    if records.is_empty() && !has_declaration {
        return Ok(None);
    }
    Ok(Some(SavedProviderProtocolEvidence {
        records,
        observations,
    }))
}

fn remember_restored_candidate_receipts(
    state: &AppState,
    records: &[ProtocolCompatibilityRecord],
    observations: &[ProtocolCompatibilityRecord],
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let mut complete_records = Vec::new();
    let mut paired_observations = Vec::new();
    for record in records {
        let pair = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
            .into_iter()
            .map(|transport| {
                observations.iter().find(|observation| {
                    observation.target.provider_id == record.target.provider_id
                        && observation.target.route_id == record.target.route_id
                        && observation.target.public_model == record.target.public_model
                        && observation.target.upstream_model == record.target.upstream_model
                        && observation.target.transport == transport
                        && observation.tested_at == record.tested_at
                        && observation.probe_version == record.probe_version
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(pair) = pair else {
            continue;
        };
        complete_records.push(record.clone());
        paired_observations.extend(pair.into_iter().cloned());
    }
    let receipt_ids = complete_records
        .iter()
        .cloned()
        .zip(paired_observations.chunks_exact(2))
        .map(|(record, observations)| {
            state.remember_restored_codex_provider_set_probe_receipt(record, observations.to_vec())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let receipt_models = receipt_ids
        .iter()
        .zip(&complete_records)
        .map(|(receipt_id, record)| (receipt_id.clone(), record.target.public_model.clone()))
        .collect();
    Ok((receipt_ids, receipt_models))
}

pub(crate) fn merge_saved_provider_protocol_records(
    state: &AppState,
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
    now: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    merge_saved_provider_protocol_records_with_graph(state, provider, records, None, now)
}

fn merge_saved_provider_protocol_records_with_graph(
    state: &AppState,
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
    providers: Option<&HashMap<String, Provider>>,
    now: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    let saved = read_saved_provider_protocol_evidence(state, provider, providers, now)?;
    merge_provider_protocol_records(
        state,
        provider,
        records,
        saved
            .as_ref()
            .map(|evidence| evidence.records.as_slice())
            .unwrap_or_default(),
        now,
    )
}

pub(crate) fn merge_provider_protocol_records(
    state: &AppState,
    provider: &Provider,
    records: &[ProtocolCompatibilityRecord],
    saved_records: &[ProtocolCompatibilityRecord],
    now: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    let mut merged = records.to_vec();
    for saved_record in saved_records {
        let newest_incoming_order = records
            .iter()
            .filter(|record| {
                record.target.public_model == saved_record.target.public_model
                    && record.target.upstream_model == saved_record.target.upstream_model
                    && record.probe_version == PROBE_PROFILE_VERSION
                    && record.expires_at >= now
                    && crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
                        provider,
                        record.target.public_model.clone(),
                        record.target.upstream_model.clone(),
                    )
                    .ok()
                    .and_then(|candidate| candidate.target_key(record.target.transport).ok())
                    .as_ref()
                        == Some(&record.target)
            })
            .map(|record| state.codex_provider_set_probe_record_order(record))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max();
        let saved_order = state.codex_provider_set_probe_record_order(saved_record)?;
        if newest_incoming_order.is_some_and(|order| order >= saved_order) {
            continue;
        }
        merged.retain(|record| {
            record.target.public_model != saved_record.target.public_model
                || record.target.upstream_model != saved_record.target.upstream_model
        });
        merged.push(saved_record.clone());
    }
    Ok(merged)
}

#[cfg(test)]
fn collect_active_failed_provider_protocol_records(
    state: &AppState,
    provider: &Provider,
    now: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    if provider.settings_config.get("codexRouting").is_some()
        || provider.uses_fixed_codex_responses_transport()
        || (provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides())
    {
        return Ok(Vec::new());
    }
    let candidates = compile_provider_probe_candidates(provider)?
        .into_iter()
        .filter(|candidate| {
            crate::codex_multirouter::provider_set::codex_model_follows_automatic_protocol(
                provider,
                &candidate.public_model,
            )
        })
        .collect::<Vec<_>>();
    let live_bundles = state.list_live_codex_provider_set_probe_receipts()?;
    active_failed_provider_protocol_records(&candidates, &live_bundles, now)
}

fn active_failed_provider_protocol_records(
    candidates: &[crate::protocol_compatibility::ProbeCandidate],
    live_bundles: &[crate::store::CodexProviderSetProbeReceiptBundle],
    now: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    let mut current = BTreeMap::new();
    for bundle in live_bundles {
        let record = &bundle.record;
        if record.probe_version != PROBE_PROFILE_VERSION || record.expires_at < now {
            continue;
        }
        let Some(candidate) = candidates.iter().find(|candidate| {
            candidate.public_model == record.target.public_model
                && candidate.upstream_model == record.target.upstream_model
        }) else {
            continue;
        };
        if candidate.target_key(record.target.transport)? != record.target {
            continue;
        }
        if record.result.readiness == ProbeReadiness::Verified
            && record.result.selected_transport == Some(record.target.transport)
        {
            continue;
        }
        current.insert(
            (
                record.target.public_model.clone(),
                record.target.upstream_model.clone(),
            ),
            record.clone(),
        );
    }
    Ok(current.into_values().collect())
}

#[tauri::command]
pub async fn preflight_universal_codex_protocol_compatibility(
    state: State<'_, AppState>,
    provider: UniversalProvider,
    on_event: Channel<ProtocolProbeProgressEvent>,
) -> Result<Option<CodexProviderProtocolPreflightOutcome>, String> {
    let codex_provider = crate::commands::run_state_blocking(state.inner(), move |state| {
        ProviderService::prepare_universal_codex_provider_from_definition(state, &provider)
            .map_err(|error| error.to_string())
    })
    .await?;
    let Some(codex_provider) = codex_provider else {
        return Ok(None);
    };
    let state = state.inner().clone();
    run_provider_preflight(
        &state,
        codex_provider,
        CodexProtocolProbeScope::AutomaticModels,
        move |event| {
            let _ = on_event.send(event);
        },
    )
    .await
    .map(Some)
}

#[tauri::command]
#[allow(non_snake_case)]
pub async fn save_codex_provider_with_protocol_preflight(
    app_handle: AppHandle,
    provider: Provider,
    originalId: Option<String>,
    addToLive: Option<bool>,
) -> Result<CodexProviderProtocolSaveOutcome, String> {
    let (provider, records, observations, protocol_applied, probe_error) =
        match automatic_codex_provider_preflight_with_app(&app_handle, provider.clone()).await {
            Ok((provider, records, observations)) => (provider, records, observations, false, None),
            Err(error) => (provider, Vec::new(), Vec::new(), false, Some(error)),
        };
    let record = records.first().cloned();

    if let Some(original_id) = originalId.as_deref() {
        let provider_for_save = provider.clone();
        let records_for_save = records.clone();
        let observations_for_save = observations.clone();
        let original_id = original_id.to_string();
        crate::commands::run_app_state_blocking(&app_handle, move |state| {
            ProviderService::update_with_protocol_state(
                state,
                AppType::Codex,
                Some(&original_id),
                provider_for_save,
                &records_for_save,
                &observations_for_save,
            )
            .map_err(|error| error.to_string())
        })
        .await
    } else {
        let provider_for_save = provider.clone();
        let records_for_save = records.clone();
        let observations_for_save = observations.clone();
        crate::commands::run_app_state_blocking(&app_handle, move |state| {
            ProviderService::add_with_protocol_state(
                state,
                AppType::Codex,
                provider_for_save,
                addToLive.unwrap_or(true),
                &records_for_save,
                &observations_for_save,
            )
            .map_err(|error| error.to_string())
        })
        .await
    }
    .map_err(|error| error.to_string())?;

    Ok(CodexProviderProtocolSaveOutcome {
        provider,
        record,
        protocol_applied,
        probe_error,
        saved: true,
    })
}

async fn run_provider_preflight<F>(
    state: &AppState,
    provider: Provider,
    scope: CodexProtocolProbeScope,
    reporter: F,
) -> Result<CodexProviderProtocolPreflightOutcome, String>
where
    F: Fn(ProtocolProbeProgressEvent) + Send + Sync,
{
    let provider_for_plan = provider.clone();
    let (providers, candidates, is_router) =
        crate::commands::run_state_blocking(state, move |state| {
            let providers = state
                .db
                .get_all_providers(AppType::Codex.as_str())
                .map_err(|error| error.to_string())?
                .into_iter()
                .collect::<HashMap<_, _>>();
            let (candidates, is_router) = compile_preflight_candidates_with_saved_evidence(
                state,
                &provider_for_plan,
                &providers,
                scope,
            )?;
            Ok((providers, candidates, is_router))
        })
        .await?;
    if scope == CodexProtocolProbeScope::AllEnabledModels && candidates.is_empty() {
        return Err("codex_protocol_probe_no_enabled_models".to_string());
    }
    let total = candidates.len();
    let state_for_batch = state.clone();
    let batch = run_candidate_batch_with_observations(candidates, |candidate| {
        let state = state_for_batch.clone();
        let reporter = &reporter;
        async move {
            let receipt_key = candidate.lease_key();
            let result = run_candidate_result_with_reporter(&state, candidate, &reporter).await?;
            crate::commands::run_state_blocking(&state, move |state| {
                state
                    .remember_protocol_probe_receipt(receipt_key, result.clone())
                    .map(|_| result)
            })
            .await
        }
    })
    .await?;
    if batch.observations.len() != batch.records.len() * 2 {
        return Err("codex_provider_set_probe_observation_mismatch".to_string());
    }
    let provider_for_finalize = provider.clone();
    let batch_finished_records = batch.records.clone();
    let (records, observations, receipt_ids, receipt_models, adaptation_preview) =
        crate::commands::run_state_blocking(state, move |state| {
            finish_provider_preflight(state, provider_for_finalize, providers, is_router, batch)
        })
        .await?;
    let probe_usage = summarize_protocol_probe_usage(state, &provider, &records).await;
    reporter(batch_finished_event(total, &batch_finished_records));
    Ok(CodexProviderProtocolPreflightOutcome {
        provider,
        adaptation_preview,
        records,
        observations,
        receipt_ids,
        receipt_models,
        protocol_applied: false,
        probe_usage,
    })
}

#[allow(clippy::type_complexity)]
fn finish_provider_preflight(
    state: &AppState,
    provider: Provider,
    providers: HashMap<String, Provider>,
    is_router: bool,
    batch: CandidateBatchRecords,
) -> Result<
    (
        Vec<ProtocolCompatibilityRecord>,
        Vec<ProtocolCompatibilityRecord>,
        Vec<String>,
        BTreeMap<String, String>,
        crate::commands::provider::CodexProviderAdaptationView,
    ),
    String,
> {
    let fresh_records = batch.records;
    let fresh_receipt_ids = fresh_records
        .iter()
        .cloned()
        .zip(batch.observations.chunks_exact(2))
        .zip(&batch.observed_at)
        .map(|((record, observations), observed_at)| {
            state.remember_observed_codex_provider_set_probe_receipt(
                record,
                observations.to_vec(),
                *observed_at,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let records = if is_router {
        fresh_records.clone()
    } else {
        merge_saved_provider_protocol_records(
            state,
            &provider,
            &fresh_records,
            Utc::now().timestamp(),
        )?
    };
    let mut observations = batch.observations;
    for fresh_record in &fresh_records {
        if !records.contains(fresh_record) {
            observations.retain(|observation| {
                observation.target.public_model != fresh_record.target.public_model
                    || observation.target.upstream_model != fresh_record.target.upstream_model
            });
        }
    }
    if !is_router {
        if let Some(saved) = collect_saved_provider_protocol_evidence(
            state,
            provider.clone(),
            Utc::now().timestamp(),
        )? {
            for observation in saved.observations {
                let selected_saved = records.iter().any(|record| {
                    record.target.public_model == observation.target.public_model
                        && record.target.upstream_model == observation.target.upstream_model
                        && record.tested_at == observation.tested_at
                        && record.probe_version == observation.probe_version
                });
                if selected_saved
                    && !observations.iter().any(|existing| {
                        existing.target == observation.target
                            && existing.tested_at == observation.tested_at
                    })
                {
                    observations.push(observation);
                }
            }
        }
    }
    let retained_saved_records = records
        .iter()
        .filter(|record| !fresh_records.contains(record))
        .cloned()
        .collect::<Vec<_>>();
    let (mut receipt_ids, mut receipt_models) =
        remember_restored_candidate_receipts(state, &retained_saved_records, &observations)?;
    for (record, receipt_id) in fresh_records.iter().zip(fresh_receipt_ids) {
        if records.contains(record) {
            receipt_models.insert(receipt_id.clone(), record.target.public_model.clone());
            receipt_ids.push(receipt_id);
        }
    }
    let adaptation_preview = crate::commands::provider::build_codex_provider_adaptation_preview(
        &provider,
        &records,
        &observations,
        &providers,
        chrono::Utc::now().timestamp(),
    )
    .map_err(|error| error.to_string())?;
    Ok((
        records,
        observations,
        receipt_ids,
        receipt_models,
        adaptation_preview,
    ))
}

#[cfg(test)]
fn remember_candidate_batch_receipts(
    state: &AppState,
    records: &[ProtocolCompatibilityRecord],
    observations: &[ProtocolCompatibilityRecord],
) -> Result<Vec<String>, String> {
    if observations.len() != records.len() * 2 {
        return Err("codex_provider_set_probe_observation_mismatch".to_string());
    }
    records
        .iter()
        .cloned()
        .zip(observations.chunks_exact(2))
        .map(|(record, observations)| {
            state.remember_codex_provider_set_probe_receipt(record, observations.to_vec())
        })
        .collect()
}

#[cfg(test)]
pub(crate) async fn automatic_codex_provider_preflight(
    state: &AppState,
    provider: Provider,
) -> Result<
    (
        Provider,
        Vec<ProtocolCompatibilityRecord>,
        Vec<ProtocolCompatibilityRecord>,
    ),
    String,
> {
    let (provider, candidates) = plan_automatic_codex_provider_preflight(state, provider)?;
    if candidates.is_empty() {
        return Ok((provider, Vec::new(), Vec::new()));
    }
    let batch = run_candidate_batch_with_observations(candidates, |candidate| {
        run_automatic_candidate_result(state, candidate)
    })
    .await?;
    Ok((provider, batch.records, batch.observations))
}

/// Variant used by async commands whose managed state must never be read on
/// the async executor. Planning and cached-result reads run on a blocking
/// worker, while network probes remain asynchronous.
pub(crate) async fn automatic_codex_provider_preflight_with_app(
    app: &AppHandle,
    provider: Provider,
) -> Result<
    (
        Provider,
        Vec<ProtocolCompatibilityRecord>,
        Vec<ProtocolCompatibilityRecord>,
    ),
    String,
> {
    let provider_for_plan = provider;
    let (provider, candidates) = crate::commands::run_app_state_blocking(app, move |state| {
        plan_automatic_codex_provider_preflight(state, provider_for_plan)
    })
    .await?;
    if candidates.is_empty() {
        return Ok((provider, Vec::new(), Vec::new()));
    }
    let app_for_probe = app.clone();
    let batch = run_candidate_batch_with_observations(candidates, move |candidate| {
        let app = app_for_probe.clone();
        async move { run_automatic_candidate_result_with_app(&app, candidate).await }
    })
    .await?;
    Ok((provider, batch.records, batch.observations))
}

fn plan_automatic_codex_provider_preflight(
    state: &AppState,
    provider: Provider,
) -> Result<(Provider, Vec<ProbeCandidate>), String> {
    if provider.uses_fixed_codex_responses_transport() {
        return Ok((provider, Vec::new()));
    }

    let providers = state
        .db
        .get_all_providers(AppType::Codex.as_str())
        .map_err(|error| error.to_string())?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let (candidates, _is_router) = compile_preflight_candidates_with_saved_evidence(
        state,
        &provider,
        &providers,
        CodexProtocolProbeScope::AutomaticModels,
    )?;
    Ok((provider, candidates))
}

fn compile_preflight_candidates_with_saved_evidence(
    state: &AppState,
    provider: &Provider,
    providers: &HashMap<String, Provider>,
    scope: CodexProtocolProbeScope,
) -> Result<(Vec<ProbeCandidate>, bool), String> {
    let (mut candidates, is_router) = compile_preflight_candidates(provider, providers, scope)?;
    if is_router
        || scope != CodexProtocolProbeScope::AutomaticModels
        || (provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides())
    {
        return Ok((candidates, is_router));
    }
    let now = Utc::now().timestamp();
    let current_records = merge_saved_provider_protocol_records(state, provider, &[], now)?;
    let (saved_profiles, saved_observations) =
        ProviderService::merge_saved_codex_protocol_state(state, provider, &[], &[], now)
            .map_err(|error| error.to_string())?;
    let reusable_verified_models = saved_profiles
        .into_iter()
        .filter(|record| {
            record.result.readiness == ProbeReadiness::Verified
                && record.result.selected_transport == Some(record.target.transport)
                && [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
                    .into_iter()
                    .all(|transport| {
                        saved_observations.iter().any(|observation| {
                            observation.target.provider_id == record.target.provider_id
                                && observation.target.route_id == record.target.route_id
                                && observation.target.public_model == record.target.public_model
                                && observation.target.upstream_model == record.target.upstream_model
                                && observation.target.transport == transport
                                && observation.tested_at == record.tested_at
                                && observation.probe_version == record.probe_version
                                && observation.result.selected_transport
                                    == record.result.selected_transport
                                && observation.result.branches.iter().eq(record
                                    .result
                                    .branches
                                    .iter()
                                    .filter(|branch| branch.assessment.transport == transport))
                        })
                    })
        })
        .map(|record| (record.target.public_model, record.target.upstream_model))
        .collect::<BTreeSet<_>>();
    candidates.retain(|candidate| {
        !reusable_verified_models.contains(&(
            candidate.public_model.clone(),
            candidate.upstream_model.clone(),
        ))
    });
    for record in current_records {
        if matches!(
            provider_api_transport_declaration_for_model(provider, &record.target.public_model),
            ProviderApiTransportDeclaration::Unsupported
        ) {
            continue;
        }
        if record.result.readiness == ProbeReadiness::Verified
            && record.result.selected_transport == Some(record.target.transport)
        {
            continue;
        }
        if candidates.iter().any(|candidate| {
            candidate.public_model == record.target.public_model
                && candidate.upstream_model == record.target.upstream_model
        }) {
            continue;
        }
        candidates.push(
            crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
                provider,
                record.target.public_model,
                record.target.upstream_model,
            )?,
        );
    }
    Ok((candidates, false))
}

fn compile_preflight_candidates(
    provider: &Provider,
    providers: &HashMap<String, Provider>,
    scope: CodexProtocolProbeScope,
) -> Result<(Vec<ProbeCandidate>, bool), String> {
    if provider.settings_config.get("codexRouting").is_some() {
        let mut candidates = compile_codex_router_probe_candidates(provider, providers)?;
        if scope == CodexProtocolProbeScope::AutomaticModels {
            candidates.retain(|candidate| {
                let effective = crate::proxy::providers::resolve_codex_v2_routed_provider(
                    provider,
                    &json!({"model": candidate.public_model}),
                    providers,
                )
                .ok()
                .flatten()
                .map(|resolved| resolved.into_effective_provider());
                effective.as_ref().is_none_or(|effective| {
                    matches!(
                        provider_api_transport_declaration_for_model(
                            effective,
                            &candidate.public_model
                        ),
                        ProviderApiTransportDeclaration::Unavailable
                    )
                })
            });
        }
        return Ok((candidates, true));
    }
    if scope == CodexProtocolProbeScope::AllEnabledModels {
        return compile_provider_probe_candidates(provider).map(|candidates| (candidates, false));
    }
    if provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides() {
        return Ok((Vec::new(), false));
    }
    compile_provider_probe_candidates(provider).map(|candidates| {
        (
            candidates
                .into_iter()
                .filter(|candidate| {
                    crate::codex_multirouter::provider_set::codex_model_follows_automatic_protocol(
                        provider,
                        &candidate.public_model,
                    ) && {
                        matches!(
                            provider_api_transport_declaration_for_model(
                                provider,
                                &candidate.public_model
                            ),
                            ProviderApiTransportDeclaration::Unavailable
                        )
                    }
                })
                .collect(),
            false,
        )
    })
}

fn batch_finished_event(
    total: usize,
    records: &[ProtocolCompatibilityRecord],
) -> ProtocolProbeProgressEvent {
    let verified = records
        .iter()
        .filter(|record| record.result.readiness == ProbeReadiness::Verified)
        .count();
    let partial = records
        .iter()
        .filter(|record| record.result.readiness == ProbeReadiness::Partial)
        .count();
    ProtocolProbeProgressEvent::BatchFinished {
        total,
        verified,
        partial,
        failed: total.saturating_sub(verified + partial),
    }
}

async fn run_candidate_and_persist(
    state: &AppState,
    candidate: ProbeCandidate,
) -> Result<ProtocolCompatibilityRecord, String> {
    let observation_candidate = candidate.clone();
    let record = run_candidate(state, candidate).await?;
    let observations = build_observation_records_for_result(
        &observation_candidate,
        &record.result,
        record.tested_at,
    )?;
    state
        .db
        .save_protocol_probe_bundle(&record, &observations)
        .map_err(|error| error.to_string())?;
    Ok(record)
}

async fn run_candidate(
    state: &AppState,
    candidate: ProbeCandidate,
) -> Result<ProtocolCompatibilityRecord, String> {
    run_candidate_batch_with(vec![candidate], |candidate| {
        run_candidate_result(state, candidate)
    })
    .await?
    .into_iter()
    .next()
    .ok_or_else(|| "protocol probe produced no record".to_string())
}

async fn run_candidate_result(
    state: &AppState,
    candidate: ProbeCandidate,
) -> Result<ProtocolCompatibilityProbeResult, String> {
    let _lease = state.try_acquire_protocol_probe(&candidate.lease_key())?;
    let client = crate::proxy::http_client::build_protocol_probe_client()?;
    Ok(run_protocol_compatibility_probe(candidate, &client).await)
}

async fn run_candidate_result_with_reporter<F>(
    state: &AppState,
    candidate: ProbeCandidate,
    reporter: &F,
) -> Result<ProtocolCompatibilityProbeResult, String>
where
    F: Fn(ProtocolProbeProgressEvent) + Send + Sync,
{
    let _lease = state.acquire_protocol_probe(&candidate.lease_key()).await?;
    let client = crate::proxy::http_client::build_protocol_probe_client()?;
    Ok(run_protocol_compatibility_probe_with_reporter(candidate, &client, reporter).await)
}

#[cfg(test)]
async fn run_automatic_candidate_result(
    state: &AppState,
    candidate: ProbeCandidate,
) -> Result<ProtocolCompatibilityProbeResult, String> {
    run_automatic_candidate_result_with(state, candidate, |candidate| {
        run_candidate_result(state, candidate)
    })
    .await
}

async fn run_automatic_candidate_result_with_app(
    app: &AppHandle,
    candidate: ProbeCandidate,
) -> Result<ProtocolCompatibilityProbeResult, String> {
    let candidate_for_cache = candidate.clone();
    let cached = crate::commands::run_app_state_blocking(app, move |state| {
        if let Some(result) =
            state.consume_protocol_probe_receipt(&candidate_for_cache.lease_key())?
        {
            return Ok(Some(result));
        }
        find_cached_candidate_result(state, &candidate_for_cache, Utc::now().timestamp())
    })
    .await?;
    if let Some(result) = cached {
        return Ok(result);
    }

    let candidate_for_lease = candidate.clone();
    let lease = crate::commands::run_app_state_blocking(app, move |state| {
        state.try_acquire_protocol_probe(&candidate_for_lease.lease_key())
    })
    .await?;
    let client = crate::proxy::http_client::build_protocol_probe_client()?;
    let result = run_protocol_compatibility_probe(candidate, &client).await;
    drop(lease);
    Ok(result)
}

#[cfg(test)]
async fn run_explicit_candidate_result_with<F, Fut>(
    state: &AppState,
    candidate: ProbeCandidate,
    execute: F,
) -> Result<ProtocolCompatibilityProbeResult, String>
where
    F: FnOnce(ProbeCandidate) -> Fut,
    Fut: Future<Output = Result<ProtocolCompatibilityProbeResult, String>>,
{
    let receipt_key = candidate.lease_key();
    let result = execute(candidate).await?;
    state.remember_protocol_probe_receipt(receipt_key, result.clone())?;
    Ok(result)
}

#[cfg(test)]
async fn run_automatic_candidate_result_with<F, Fut>(
    state: &AppState,
    candidate: ProbeCandidate,
    execute: F,
) -> Result<ProtocolCompatibilityProbeResult, String>
where
    F: FnOnce(ProbeCandidate) -> Fut,
    Fut: Future<Output = Result<ProtocolCompatibilityProbeResult, String>>,
{
    if let Some(result) = state.consume_protocol_probe_receipt(&candidate.lease_key())? {
        return Ok(result);
    }
    if let Some(result) = find_cached_candidate_result(state, &candidate, Utc::now().timestamp())? {
        return Ok(result);
    }
    execute(candidate).await
}

fn find_cached_candidate_result(
    state: &AppState,
    candidate: &ProbeCandidate,
    now: i64,
) -> Result<Option<ProtocolCompatibilityProbeResult>, String> {
    Ok(find_cached_candidate_record(state, candidate, now)?.map(|record| record.result))
}

fn find_cached_candidate_record(
    state: &AppState,
    candidate: &ProbeCandidate,
    now: i64,
) -> Result<Option<ProtocolCompatibilityRecord>, String> {
    let mut newest: Option<ProtocolCompatibilityRecord> = None;
    for transport in [TransportKind::OpenAiResponses, TransportKind::OpenAiChat] {
        let target = target_for_candidate(candidate, transport)?;
        let Some(record) = state
            .db
            .get_protocol_compatibility_result(&target)
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        if record.probe_version != PROBE_PROFILE_VERSION
            || record.expires_at < now
            || record.result.readiness != ProbeReadiness::Verified
            || record.result.selected_transport != Some(transport)
        {
            continue;
        }
        if newest
            .as_ref()
            .is_none_or(|current| record.tested_at > current.tested_at)
        {
            newest = Some(record);
        }
    }
    Ok(newest)
}

async fn run_candidate_batch_with<F, Fut>(
    candidates: Vec<ProbeCandidate>,
    execute: F,
) -> Result<Vec<ProtocolCompatibilityRecord>, String>
where
    F: FnMut(ProbeCandidate) -> Fut,
    Fut: Future<Output = Result<ProtocolCompatibilityProbeResult, String>>,
{
    Ok(run_candidate_batch_with_observations(candidates, execute)
        .await?
        .records)
}

#[derive(Debug)]
struct CandidateBatchRecords {
    records: Vec<ProtocolCompatibilityRecord>,
    observations: Vec<ProtocolCompatibilityRecord>,
    observed_at: Vec<Instant>,
}

async fn run_candidate_batch_with_observations<F, Fut>(
    candidates: Vec<ProbeCandidate>,
    mut execute: F,
) -> Result<CandidateBatchRecords, String>
where
    F: FnMut(ProbeCandidate) -> Fut,
    Fut: Future<Output = Result<ProtocolCompatibilityProbeResult, String>>,
{
    // Deduplicate before scheduling: aliases must not race for the same lease
    // or issue duplicate billable requests. Keep assembly in original order.
    let mut seen = BTreeSet::new();
    let unique_candidates = candidates
        .iter()
        .filter(|candidate| seen.insert(candidate.lease_key()))
        .cloned()
        .collect::<Vec<_>>();
    let results_by_target: HashMap<String, (ProtocolCompatibilityProbeResult, i64, Instant)> =
        stream::iter(unique_candidates)
            .map(|candidate| {
                let key = candidate.lease_key();
                let result = execute(candidate);
                async move {
                    result
                        .await
                        .map(|result| (key, (result, Utc::now().timestamp(), Instant::now())))
                }
            })
            .buffer_unordered(PROBE_MODEL_CONCURRENCY)
            .try_collect()
            .await?;
    let mut records = Vec::with_capacity(candidates.len());
    let mut observations = Vec::with_capacity(candidates.len() * 2);
    let mut observed_at = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let execution_key = candidate.lease_key();
        let (result, tested_at, original_observed_at) = results_by_target[&execution_key].clone();
        observations.extend(build_observation_records_for_result(
            &candidate, &result, tested_at,
        )?);
        records.push(build_record_for_result(&candidate, result, tested_at)?);
        observed_at.push(original_observed_at);
    }
    Ok(CandidateBatchRecords {
        records,
        observations,
        observed_at,
    })
}

fn build_record_for_result(
    candidate: &ProbeCandidate,
    result: ProtocolCompatibilityProbeResult,
    tested_at: i64,
) -> Result<ProtocolCompatibilityRecord, String> {
    let selected_transport = result.selected_transport.unwrap_or(candidate.transport);
    let target = target_for_candidate(candidate, selected_transport)?;
    let ttl = if result.readiness == ProbeReadiness::Verified {
        VERIFIED_TTL_SECONDS
    } else {
        UNVERIFIED_TTL_SECONDS
    };
    Ok(ProtocolCompatibilityRecord::new(
        target,
        result,
        tested_at,
        tested_at + ttl,
    ))
}

fn build_observation_records_for_result(
    candidate: &ProbeCandidate,
    result: &ProtocolCompatibilityProbeResult,
    tested_at: i64,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
        .into_iter()
        .map(|transport| {
            let branch = result
                .branches
                .iter()
                .find(|branch| branch.assessment.transport == transport)
                .cloned();
            let readiness = branch
                .as_ref()
                .map(|branch| {
                    if branch.assessment.is_complete() {
                        ProbeReadiness::Verified
                    } else if branch.assessment.baseline == ProbeStageStatus::Passed {
                        ProbeReadiness::Partial
                    } else {
                        ProbeReadiness::Unverified
                    }
                })
                .unwrap_or(ProbeReadiness::Unverified);
            let ttl = if readiness == ProbeReadiness::Verified {
                VERIFIED_TTL_SECONDS
            } else {
                UNVERIFIED_TTL_SECONDS
            };
            Ok(ProtocolCompatibilityRecord::new(
                target_for_candidate(candidate, transport)?,
                ProtocolCompatibilityProbeResult {
                    selected_transport: result.selected_transport,
                    readiness,
                    branches: branch.into_iter().collect(),
                },
                tested_at,
                tested_at + ttl,
            ))
        })
        .collect()
}

fn target_for_candidate(
    candidate: &ProbeCandidate,
    transport: TransportKind,
) -> Result<ProbeTargetKey, String> {
    candidate.target_key(transport)
}

#[tauri::command]
pub async fn get_codex_protocol_compatibility(
    app_handle: AppHandle,
    target: ProbeTargetKey,
) -> Result<ReasoningCompatibilityInspection, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        inspect_reasoning_compatibility(state, target)
    })
    .await
}

#[tauri::command]
pub async fn list_codex_protocol_probe_observations(
    app_handle: AppHandle,
    provider_id: String,
) -> Result<Vec<ProtocolCompatibilityRecord>, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        let provider_id = required("providerId", &provider_id)?;
        ProviderService::list_codex_protocol_probe_observations(state, provider_id)
            .map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn plan_codex_reasoning_override(
    app_handle: AppHandle,
    request: PlanReasoningOverrideRequest,
) -> Result<ReasoningOverridePlan, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        plan_reasoning_override(state, request)
    })
    .await
}

#[tauri::command]
pub async fn apply_codex_reasoning_override(
    app_handle: AppHandle,
    request: ApplyReasoningOverrideRequest,
) -> Result<ReasoningCompatibilityInspection, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        apply_reasoning_override(state, request)
    })
    .await
}

#[tauri::command]
pub async fn clear_codex_reasoning_override(
    app_handle: AppHandle,
    request: ClearReasoningOverrideRequest,
) -> Result<ReasoningCompatibilityInspection, String> {
    crate::commands::run_app_state_blocking(&app_handle, move |state| {
        clear_reasoning_override(state, request)
    })
    .await
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use std::future::Future;

    macro_rules! assert_async_app_command {
        ($name:ident, $command:path, $request:ty, $output:ty) => {
            #[allow(dead_code)]
            fn $name(
                app_handle: AppHandle,
                request: $request,
            ) -> impl Future<Output = Result<$output, String>> + Send {
                $command(app_handle, request)
            }
        };
    }

    assert_async_app_command!(
        prepare_codex_provider_set_batch_is_async,
        prepare_codex_provider_set_batch,
        PrepareCodexProviderSetBatchRequest,
        CodexProviderSetBatchPreview
    );
    assert_async_app_command!(
        commit_codex_provider_set_batch_is_async,
        commit_codex_provider_set_batch,
        CommitCodexProviderSetBatchRequest,
        CodexProviderSetBatchCommitOutcome
    );
    assert_async_app_command!(
        prepare_codex_provider_set_is_async,
        prepare_codex_provider_set,
        PrepareCodexProviderSetRequest,
        CodexProviderSetPreview
    );
    assert_async_app_command!(
        commit_codex_provider_set_is_async,
        commit_codex_provider_set,
        CommitCodexProviderSetRequest,
        CodexProviderSetCommitOutcome
    );
    assert_async_app_command!(
        get_codex_protocol_compatibility_is_async,
        get_codex_protocol_compatibility,
        ProbeTargetKey,
        ReasoningCompatibilityInspection
    );
    assert_async_app_command!(
        list_codex_protocol_probe_observations_is_async,
        list_codex_protocol_probe_observations,
        String,
        Vec<ProtocolCompatibilityRecord>
    );
    assert_async_app_command!(
        plan_codex_reasoning_override_is_async,
        plan_codex_reasoning_override,
        PlanReasoningOverrideRequest,
        ReasoningOverridePlan
    );
    assert_async_app_command!(
        apply_codex_reasoning_override_is_async,
        apply_codex_reasoning_override,
        ApplyReasoningOverrideRequest,
        ReasoningCompatibilityInspection
    );
    assert_async_app_command!(
        clear_codex_reasoning_override_is_async,
        clear_codex_reasoning_override,
        ClearReasoningOverrideRequest,
        ReasoningCompatibilityInspection
    );

    #[test]
    fn provider_page_protocol_commands_use_async_blocking_dispatch() {
        let _ = (
            prepare_codex_provider_set_batch_is_async,
            commit_codex_provider_set_batch_is_async,
            prepare_codex_provider_set_is_async,
            commit_codex_provider_set_is_async,
            get_codex_protocol_compatibility_is_async,
            list_codex_protocol_probe_observations_is_async,
            plan_codex_reasoning_override_is_async,
            apply_codex_reasoning_override_is_async,
            clear_codex_reasoning_override_is_async,
        );
    }
}

pub(crate) fn inspect_reasoning_compatibility(
    state: &AppState,
    target: ProbeTargetKey,
) -> Result<ReasoningCompatibilityInspection, String> {
    validate_override_target(&target)?;
    let profile = state
        .db
        .get_protocol_compatibility_result(&target)
        .map_err(|error| error.to_string())?;
    let manual_override = state
        .db
        .get_reasoning_manual_override(&target)
        .map_err(|error| error.to_string())?;
    let revision = state
        .db
        .get_reasoning_manual_override_revision(&target)
        .map_err(|error| error.to_string())?;
    let effective_projection = manual_override
        .as_ref()
        .map(|record| record.projection)
        .or_else(|| {
            profile
                .as_ref()
                .map(|record| record.automatic_reasoning_projection(Utc::now().timestamp()))
        })
        .unwrap_or(ReasoningProjection::None);
    Ok(ReasoningCompatibilityInspection {
        target,
        profile,
        manual_override,
        effective_projection,
        revision,
    })
}

pub(crate) fn plan_reasoning_override(
    state: &AppState,
    request: PlanReasoningOverrideRequest,
) -> Result<ReasoningOverridePlan, String> {
    validate_override_target(&request.target)?;
    if request.reason.trim().is_empty() {
        return Err("validation_failed: reason is required".to_string());
    }
    if request.expected_revision < 0 {
        return Err("validation_failed: expectedRevision must be non-negative".to_string());
    }
    let current_revision = state
        .db
        .get_reasoning_manual_override_revision(&request.target)
        .map_err(|error| error.to_string())?;
    if current_revision != request.expected_revision {
        return Err("revision_conflict".to_string());
    }
    let observed = state
        .db
        .get_protocol_compatibility_result(&request.target)
        .map_err(|error| error.to_string())?
        .as_ref()
        .map(observed_reasoning_semantic)
        .unwrap_or(ReasoningSemantic::None);
    request
        .override_spec
        .validate_against(observed)
        .and_then(|_| {
            request
                .override_spec
                .validate_projection(request.projection)
        })
        .map_err(|error| format!("validation_failed: {error}"))?;

    let plan_token = Uuid::new_v4().simple().to_string();
    let plan = ReasoningOverridePlan {
        plan_token: plan_token.clone(),
        target: request.target.clone(),
        expected_revision: request.expected_revision,
        next_revision: request.expected_revision + 1,
        override_spec: request.override_spec,
        projection: request.projection,
        reason: request.reason.trim().to_string(),
    };
    let mut plans = reasoning_override_plans()
        .lock()
        .map_err(|_| "override_plan_lock_failed".to_string())?;
    plans.retain(|_, pending| pending.expires_at > Instant::now());
    plans.insert(
        plan_token,
        PendingReasoningOverridePlan {
            request,
            expires_at: Instant::now() + OVERRIDE_PLAN_TTL,
        },
    );
    Ok(plan)
}

pub(crate) fn apply_reasoning_override(
    state: &AppState,
    request: ApplyReasoningOverrideRequest,
) -> Result<ReasoningCompatibilityInspection, String> {
    let pending = {
        let plans = reasoning_override_plans()
            .lock()
            .map_err(|_| "override_plan_lock_failed".to_string())?;
        plans
            .get(request.plan_token.trim())
            .cloned()
            .ok_or_else(|| "approval_required: invalid plan token".to_string())?
    };
    if pending.expires_at <= Instant::now() {
        return Err("approval_required: expired plan token".to_string());
    }
    if request.expected_revision != pending.request.expected_revision {
        return Err("revision_conflict".to_string());
    }
    state
        .db
        .save_reasoning_manual_override(
            &pending.request.target,
            pending.request.override_spec,
            pending.request.projection,
            &pending.request.reason,
            Utc::now().timestamp(),
            request.expected_revision,
        )
        .map_err(|error| error.to_string())?;
    reasoning_override_plans()
        .lock()
        .map_err(|_| "override_plan_lock_failed".to_string())?
        .remove(request.plan_token.trim());
    inspect_reasoning_compatibility(state, pending.request.target)
}

pub(crate) fn clear_reasoning_override(
    state: &AppState,
    request: ClearReasoningOverrideRequest,
) -> Result<ReasoningCompatibilityInspection, String> {
    validate_override_target(&request.target)?;
    state
        .db
        .clear_reasoning_manual_override(
            &request.target,
            request.expected_revision,
            Utc::now().timestamp(),
        )
        .map_err(|error| error.to_string())?;
    inspect_reasoning_compatibility(state, request.target)
}

fn observed_reasoning_semantic(record: &ProtocolCompatibilityRecord) -> ReasoningSemantic {
    let Some(selected_transport) = record.result.selected_transport else {
        return ReasoningSemantic::None;
    };
    record
        .result
        .branches
        .iter()
        .find(|branch| branch.assessment.transport == selected_transport)
        .map(|branch| branch.reasoning_shape.semantic)
        .unwrap_or(ReasoningSemantic::None)
}

fn validate_override_target(target: &ProbeTargetKey) -> Result<(), String> {
    if target.provider_id.trim().is_empty()
        || target.public_model.trim().is_empty()
        || target.upstream_model.trim().is_empty()
        || target.endpoint_fingerprint.trim().is_empty()
        || target.authentication_kind.trim().is_empty()
    {
        return Err("invalid_target".to_string());
    }
    Ok(())
}

fn required<'a>(field: &str, value: &'a str) -> Result<&'a str, String> {
    let value = value.trim();
    if value.is_empty() {
        Err(format!("{field} is required"))
    } else {
        Ok(value)
    }
}

fn parse_transport_hint(value: Option<&str>) -> TransportKind {
    match value
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "responses" | "openai_responses" => TransportKind::OpenAiResponses,
        _ => TransportKind::OpenAiChat,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_reasoning_override, batch_finished_event, build_observation_records_for_result,
        clear_reasoning_override, commit_codex_provider_set_batch_internal_with_publisher,
        commit_codex_provider_set_internal_with_publisher, compile_preflight_candidates,
        find_cached_candidate_result, inspect_reasoning_compatibility, plan_reasoning_override,
        prepare_codex_provider_set_batch_internal, prepare_codex_provider_set_internal,
        remember_candidate_batch_receipts, run_automatic_candidate_result_with,
        run_candidate_batch_with, run_candidate_batch_with_observations,
        run_explicit_candidate_result_with, summarize_protocol_probe_usage,
        sync_current_provider_after_codex_provider_set_commit_for_sources,
        ApplyReasoningOverrideRequest, ClearReasoningOverrideRequest, CodexProtocolProbeScope,
        CodexProviderSetBatchSourceRequest, CodexProviderSetCommitIntent,
        CodexProviderSetCommitStatus, CommitCodexProviderSetBatchRequest,
        CommitCodexProviderSetRequest, PlanReasoningOverrideRequest,
        PrepareCodexProviderSetBatchRequest, PrepareCodexProviderSetRequest,
    };
    use crate::protocol_compatibility::{
        HistoryReplay, ManualReasoningOverride, ProbeCandidate, ProbeReadiness, ProbeTargetKey,
        ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord, ProtocolProbeProgressEvent,
        ReasoningProjection, ReasoningSemantic, ReasoningSource, TransportKind,
    };
    use crate::provider::{CodexProtocolMode, CodexProtocolOverride, Provider, ProviderMeta};
    use crate::{app_config::AppType, database::Database, store::AppState, AppError};
    use serde_json::json;
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    fn alias_candidate(provider_id: &str, route_id: &str, public_model: &str) -> ProbeCandidate {
        ProbeCandidate::new(
            Some(provider_id),
            Some(route_id),
            public_model,
            "Qwen/Qwen3.8",
            TransportKind::OpenAiResponses,
            "https://vllm.example/v1",
            "bearer",
        )
        .unwrap()
        .with_bearer_token("probe-secret")
        .unwrap()
    }

    fn ordinary_provider() -> Provider {
        Provider {
            id: "provider-a".to_string(),
            name: "Provider A".to_string(),
            settings_config: json!({
                "auth": {"OPENAI_API_KEY": "probe-secret"},
                "apiFormat": "openai_responses",
                "config": "model = \"model-a\"\nmodel_provider = \"provider-a\"\n[model_providers.provider-a]\nbase_url = \"https://example.test/v1\"\nwire_api = \"responses\"\n",
                "modelCatalog": {"models": [
                    {"model": "model-a", "upstreamModel": "model-a"},
                    {"model": "model-b", "upstreamModel": "model-b"}
                ]}
            }),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: Some(ProviderMeta {
                api_format: Some("openai_responses".to_string()),
                ..ProviderMeta::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    fn router_provider(target_provider_id: &str) -> Provider {
        Provider::with_id(
            "router-provider".to_string(),
            "Router Provider".to_string(),
            json!({
                "auth": {},
                "baseUrl": "http://127.0.0.1:15721/v1",
                "config": "model = \"model-a\"\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "defaultRouteId": "target-route",
                    "routes": [{
                        "id": "target-route",
                        "enabled": true,
                        "targetProviderId": target_provider_id,
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        )
    }

    fn probe_record(
        public_model: &str,
        transport: Option<TransportKind>,
        readiness: ProbeReadiness,
    ) -> ProtocolCompatibilityRecord {
        let candidate = alias_candidate("provider-a", "route-a", public_model);
        super::build_record_for_result(
            &candidate,
            ProtocolCompatibilityProbeResult {
                selected_transport: transport,
                readiness,
                branches: Vec::new(),
            },
            chrono::Utc::now().timestamp(),
        )
        .expect("build record")
    }

    #[tokio::test]
    async fn protocol_probe_usage_uses_reported_tokens_provider_multiplier_and_model_pricing(
    ) -> Result<(), AppError> {
        let db = Arc::new(Database::memory().expect("memory database"));
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT OR REPLACE INTO model_pricing (
                    model_id, display_name, input_cost_per_million, output_cost_per_million,
                    cache_read_cost_per_million, cache_creation_cost_per_million
                 ) VALUES ('priced-model', 'Priced model', '1', '2', '0.1', '0')",
                [],
            )
            .expect("seed probe pricing");
        }
        let state = AppState::new(db);
        let mut provider = ordinary_provider();
        provider
            .meta
            .as_mut()
            .expect("provider meta")
            .cost_multiplier = Some("2".to_string());
        let target = crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
            &provider,
            "priced-model".to_string(),
            "priced-model".to_string(),
        )
        .expect("compile candidate")
        .target_key(TransportKind::OpenAiResponses)
        .expect("target");
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_responses",
            "readiness": "verified",
            "branches": [{
                "assessment": {
                    "transport": "open_ai_responses",
                    "baseline": "passed",
                    "streaming": "passed",
                    "forced_tool": "passed",
                    "continuation": "passed"
                },
                "reasoning_shape": {
                    "semantic": "readable",
                    "source": "native_responses",
                    "pre_tool_visible_content": "absent"
                },
                "tool_schema_dialect": "open_ai",
                "history_replay": "native_only",
                "evidence": [{
                    "status_code": 200,
                    "paths": [],
                    "fields": [],
                    "event_types": [],
                    "usage": {
                        "inputTokens": 100,
                        "outputTokens": 50,
                        "cacheReadTokens": 20,
                        "cacheCreationTokens": 0,
                        "totalTokens": 150
                    }
                }, {
                    "status_code": 200,
                    "paths": [],
                    "fields": [],
                    "event_types": []
                }],
                "failures": []
            }]
        }))
        .expect("probe result");
        let record = ProtocolCompatibilityRecord::new(target, result, 100, 200);

        let summary = summarize_protocol_probe_usage(&state, &provider, &[record]).await;

        assert_eq!(summary.input_tokens, 100);
        assert_eq!(summary.output_tokens, 50);
        assert_eq!(summary.cache_read_tokens, 20);
        assert_eq!(summary.total_tokens, 150);
        assert_eq!(summary.reported_responses, 1);
        assert_eq!(summary.successful_responses, 2);
        assert_eq!(summary.estimated_cost_usd.as_deref(), Some("0.000364"));
        assert_eq!(summary.priced_models, vec!["priced-model"]);
        assert!(summary.unpriced_models.is_empty());
        Ok(())
    }

    fn provider_set_record(
        provider: &Provider,
        public_model: &str,
        upstream_model: &str,
        transport: TransportKind,
        tested_at: i64,
    ) -> ProtocolCompatibilityRecord {
        let target = crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
            provider,
            public_model.to_string(),
            upstream_model.to_string(),
        )
        .expect("compile Provider Set candidate")
        .target_key(transport)
        .expect("provider set target");
        ProtocolCompatibilityRecord::new(
            target,
            ProtocolCompatibilityProbeResult {
                selected_transport: Some(transport),
                readiness: ProbeReadiness::Verified,
                branches: Vec::new(),
            },
            tested_at,
            tested_at + 600,
        )
    }

    fn remember_provider_set_receipt(
        state: &AppState,
        record: ProtocolCompatibilityRecord,
    ) -> String {
        let fixture_provider = ordinary_provider();
        let observations = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
            .into_iter()
            .map(|transport| {
                let candidate =
                    crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
                        &fixture_provider,
                        record.target.public_model.clone(),
                        record.target.upstream_model.clone(),
                    )
                    .expect("compile fixture Provider Set candidate");
                let mut target = candidate
                    .target_key(transport)
                    .expect("fixture Provider Set target");
                target.provider_id = record.target.provider_id.clone();
                target.route_id = record.target.route_id.clone();
                target.credential_fingerprint = record.target.credential_fingerprint.clone();
                target.request_policy_fingerprint =
                    record.target.request_policy_fingerprint.clone();
                ProtocolCompatibilityRecord::new(
                    target,
                    ProtocolCompatibilityProbeResult {
                        selected_transport: record.result.selected_transport,
                        readiness: record.result.readiness,
                        branches: record
                            .result
                            .branches
                            .iter()
                            .filter(|branch| branch.assessment.transport == transport)
                            .cloned()
                            .collect(),
                    },
                    record.tested_at,
                    record.expires_at,
                )
            })
            .collect();
        state
            .remember_codex_provider_set_probe_receipt(record, observations)
            .expect("remember Provider Set receipt bundle")
    }

    fn api_declared_provider(chat_only: bool) -> Provider {
        let mut provider = ordinary_provider();
        for (index, model) in provider.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            model["protocolCapability"] = json!({
                "schemaVersion": 1,
                "source": "provider_api",
                "baseUrl": "https://example.test/v1",
                "upstreamModel": model["upstreamModel"],
                "supportedEndpoints": [if chat_only || index == 0 {
                    "openai_chat"
                } else {
                    "openai_responses"
                }],
                "supportsTools": true
            });
        }
        provider
    }

    fn provider_set_observations(
        provider: &Provider,
        record: &ProtocolCompatibilityRecord,
    ) -> Vec<ProtocolCompatibilityRecord> {
        [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
            .into_iter()
            .map(|transport| {
                let mut observation = provider_set_record(
                    provider,
                    &record.target.public_model,
                    &record.target.upstream_model,
                    transport,
                    record.tested_at,
                );
                observation.result.selected_transport = record.result.selected_transport;
                observation.result.readiness = record.result.readiness;
                observation
            })
            .collect()
    }

    fn commit_verified_provider_set_record(
        state: &AppState,
        provider: Provider,
        record: &ProtocolCompatibilityRecord,
        now: i64,
    ) -> Provider {
        let receipt_id = state
            .remember_codex_provider_set_probe_receipt(
                record.clone(),
                provider_set_observations(&provider, record),
            )
            .unwrap();
        let preview = prepare_codex_provider_set_internal(
            state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: vec![receipt_id.clone()],
            },
            now,
        )
        .unwrap();
        commit_codex_provider_set_internal_with_publisher(
            state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: vec![receipt_id],
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap()
        .snapshot
        .logical_provider
    }

    #[test]
    fn same_second_successful_retry_commit_retires_prior_failed_probe() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let provider = api_declared_provider(true);
        let now = chrono::Utc::now().timestamp();
        let mut failed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        state
            .remember_codex_provider_set_probe_receipt(
                failed.clone(),
                provider_set_observations(&provider, &failed),
            )
            .unwrap();
        let passed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        let saved = commit_verified_provider_set_record(&state, provider, &passed, now);
        let restored = super::restore_provider_protocol_evidence(&state, saved.clone(), now)
            .unwrap()
            .unwrap();

        assert_eq!(
            restored.records,
            vec![passed],
            "an older same-second failure cannot revive after the successful retry commits"
        );
        assert!(
            super::collect_active_failed_provider_protocol_records(&state, &saved, now)
                .unwrap()
                .is_empty()
        );
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: saved,
                receipt_ids: restored.receipt_ids,
            },
            now,
        )
        .unwrap();
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiChat
            }
        ));
    }

    #[test]
    fn same_second_failure_after_successful_commit_still_blocks() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let provider = api_declared_provider(true);
        let now = chrono::Utc::now().timestamp();
        let passed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        let saved = commit_verified_provider_set_record(&state, provider, &passed, now);
        let mut failed = provider_set_record(
            &saved,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        state
            .remember_codex_provider_set_probe_receipt(
                failed.clone(),
                provider_set_observations(&saved, &failed),
            )
            .unwrap();
        let restored = super::restore_provider_protocol_evidence(&state, saved.clone(), now)
            .unwrap()
            .unwrap();
        assert_eq!(restored.records, vec![failed]);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: saved,
                receipt_ids: Vec::new(),
            },
            now,
        )
        .unwrap();
        let crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { models } =
            preview.plan
        else {
            panic!("a genuinely newer same-second failed probe must remain authoritative");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "model-a");
    }

    #[test]
    fn same_second_new_failure_blocks_an_older_positive_receipt_before_commit() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let provider = api_declared_provider(true);
        let now = chrono::Utc::now().timestamp();
        let passed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        let passed_id = state
            .remember_codex_provider_set_probe_receipt(
                passed.clone(),
                provider_set_observations(&provider, &passed),
            )
            .unwrap();
        let mut failed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        state
            .remember_codex_provider_set_probe_receipt(
                failed.clone(),
                provider_set_observations(&provider, &failed),
            )
            .unwrap();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids: vec![passed_id],
            },
            now,
        )
        .unwrap();
        let crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { models } =
            preview.plan
        else {
            panic!("receipt issuance and commit time cannot supersede a newer failed test");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "model-a");
    }

    #[test]
    fn uncommitted_positive_receipt_cannot_hide_an_older_active_failure() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let provider = api_declared_provider(true);
        let now = chrono::Utc::now().timestamp();
        let mut failed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        state
            .remember_codex_provider_set_probe_receipt(
                failed.clone(),
                provider_set_observations(&provider, &failed),
            )
            .unwrap();
        let positive = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        state
            .remember_codex_provider_set_probe_receipt(
                positive.clone(),
                provider_set_observations(&provider, &positive),
            )
            .unwrap();

        let active =
            super::collect_active_failed_provider_protocol_records(&state, &provider, now).unwrap();
        assert_eq!(
            active,
            vec![failed],
            "a positive receipt is not authoritative until its database commit succeeds"
        );
    }

    #[test]
    fn same_second_restored_old_failure_keeps_original_observation_order() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let provider = api_declared_provider(true);
        let now = chrono::Utc::now().timestamp();
        let mut failed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        let failed_observations = provider_set_observations(&provider, &failed);
        state
            .remember_codex_provider_set_probe_receipt(failed.clone(), failed_observations.clone())
            .unwrap();
        let passed = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        state
            .remember_codex_provider_set_probe_receipt(
                passed.clone(),
                provider_set_observations(&provider, &passed),
            )
            .unwrap();
        let (reissued_ids, _) = super::remember_restored_candidate_receipts(
            &state,
            std::slice::from_ref(&failed),
            &failed_observations,
        )
        .unwrap();
        assert_eq!(
            super::collect_active_failed_provider_protocol_records(&state, &provider, now)
                .unwrap(),
            vec![failed.clone()],
            "restoring an old failure cannot make it newer, but it remains blocking until success commits"
        );
        let saved = commit_verified_provider_set_record(&state, provider, &passed, now);
        assert!(
            super::collect_active_failed_provider_protocol_records(&state, &saved, now)
                .unwrap()
                .is_empty()
        );
        assert!(state
            .get_codex_provider_set_probe_receipts(&reissued_ids)
            .is_err());
        let restored = super::restore_provider_protocol_evidence(&state, saved, now)
            .unwrap()
            .unwrap();
        assert_eq!(restored.records, vec![passed]);
    }

    #[test]
    fn observations_keep_the_original_selection_timestamp() {
        let provider = api_declared_provider(true);
        let record = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            100,
        );
        let candidate = crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
            &provider,
            "model-a".to_string(),
            "model-a".to_string(),
        )
        .unwrap();
        let observations =
            build_observation_records_for_result(&candidate, &record.result, record.tested_at)
                .unwrap();
        assert_eq!(observations.len(), 2);
        assert!(
            observations
                .iter()
                .all(|observation| observation.tested_at == record.tested_at),
            "creating observations later must not invent a different test timestamp"
        );
    }

    fn superseded_positive_receipt_fixture(
        state: &AppState,
        now: i64,
    ) -> (Provider, String, Vec<ProtocolCompatibilityRecord>) {
        let provider = api_declared_provider(false);
        let older = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiChat,
            now,
        );
        let older_id = state
            .remember_codex_provider_set_probe_receipt(
                older.clone(),
                provider_set_observations(&provider, &older),
            )
            .unwrap();
        let newer = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        let expected_observations = provider_set_observations(&provider, &newer);
        let saved = commit_verified_provider_set_record(state, provider, &newer, now);
        (saved, older_id, expected_observations)
    }

    #[test]
    fn same_second_single_recommit_preserves_the_retained_selected_observation_pair() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let now = chrono::Utc::now().timestamp();
        let (provider, older_id, expected_observations) =
            superseded_positive_receipt_fixture(&state, now);
        let provider_lists_before_prepare = Database::codex_provider_list_read_count();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: vec![older_id.clone()],
            },
            now,
        )
        .unwrap();
        assert_eq!(
            Database::codex_provider_list_read_count() - provider_lists_before_prepare,
            1,
            "preview should use its planning graph to find saved evidence"
        );
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiResponses
            }
        ));
        let provider_lists_before_commit = Database::codex_provider_list_read_count();
        let committed = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: vec![older_id],
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap();
        assert_eq!(
            Database::codex_provider_list_read_count() - provider_lists_before_commit,
            2,
            "commit should read one planning snapshot and one post-save editor inventory"
        );
        let mut saved_observations = state
            .db
            .list_protocol_probe_observations("provider-a")
            .unwrap();
        saved_observations
            .sort_by_key(|record| record.target.transport == TransportKind::OpenAiChat);
        let mut expected_observations = expected_observations;
        expected_observations
            .sort_by_key(|record| record.target.transport == TransportKind::OpenAiChat);
        assert_eq!(
            saved_observations, expected_observations,
            "supplied superseded proof cannot overwrite the retained aggregate's pair"
        );
        let restored = super::restore_provider_protocol_evidence(
            &state,
            committed.snapshot.logical_provider,
            now,
        )
        .unwrap()
        .unwrap();
        assert_eq!(restored.receipt_ids.len(), 1);
    }

    #[test]
    fn same_second_batch_recommit_preserves_the_retained_selected_observation_pair() {
        let state = AppState::new(Arc::new(Database::memory().unwrap()));
        let now = chrono::Utc::now().timestamp();
        let (provider, older_id, expected_observations) =
            superseded_positive_receipt_fixture(&state, now);
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider: provider.clone(),
            receipt_ids: vec![older_id],
        }];
        let router = router_provider(&provider.id);
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .unwrap();
        let committed = commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources,
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap();
        let mut saved_observations = state
            .db
            .list_protocol_probe_observations("provider-a")
            .unwrap();
        saved_observations
            .sort_by_key(|record| record.target.transport == TransportKind::OpenAiChat);
        let mut expected_observations = expected_observations;
        expected_observations
            .sort_by_key(|record| record.target.transport == TransportKind::OpenAiChat);
        assert_eq!(
            saved_observations, expected_observations,
            "batch commit must keep the retained aggregate and its pair together"
        );
        let restored = super::restore_provider_protocol_evidence(
            &state,
            committed.source_snapshots[0].logical_provider.clone(),
            now,
        )
        .unwrap()
        .unwrap();
        assert_eq!(restored.receipt_ids.len(), 1);
    }

    #[test]
    fn api_declared_provider_prepare_commit_and_restore_need_no_probe_receipts() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            200,
        )
        .expect("declared transport can be prepared without inference requests");
        assert!(db.get_all_providers("codex").unwrap().is_empty());
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiChat
            }
        ));
        let reads_before_commit = Database::codex_provider_list_read_count();
        let committed = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: Vec::new(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            200,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap();
        assert_eq!(
            Database::codex_provider_list_read_count() - reads_before_commit,
            2,
            "one provider graph to plan the save and one committed editor snapshot"
        );
        assert_eq!(
            committed.snapshot.logical_provider.settings_config["apiFormat"],
            "openai_chat"
        );
        let restored = super::restore_provider_protocol_evidence(
            &state,
            committed.snapshot.logical_provider,
            201,
        )
        .unwrap()
        .expect("reopening uses declarations without fabricated probe evidence");
        assert!(restored.records.is_empty());
        assert!(restored.observations.is_empty());
        assert!(restored.receipt_ids.is_empty());
        assert!(db
            .list_protocol_compatibility_profiles("provider-a")
            .unwrap()
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn api_declared_batch_preserves_mixed_protocols_without_probe_profiles() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(false);
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider: provider.clone(),
            receipt_ids: Vec::new(),
        }];
        let router = router_provider(&provider.id);
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            200,
        )
        .unwrap();
        assert!(!preview.blocked);
        assert!(db.get_all_providers("codex").unwrap().is_empty());
        let committed = commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources,
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            200,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap();
        assert!(matches!(
            committed.preview.source_previews[0].plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Split { .. }
        ));
        for id in [
            "provider-a",
            "provider-a--ccsm-chat",
            "provider-a--ccsm-responses",
        ] {
            assert!(db
                .list_protocol_compatibility_profiles(id)
                .unwrap()
                .is_empty());
            assert!(db.list_protocol_probe_observations(id).unwrap().is_empty());
        }
    }

    #[test]
    fn partial_saved_evidence_restores_without_certifying_missing_models() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        db.save_provider("codex", &provider).unwrap();
        let record = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            100,
        );
        let observations = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
            .into_iter()
            .map(|transport| {
                let mut observation =
                    provider_set_record(&provider, "model-a", "model-a", transport, 100);
                observation.result.selected_transport = record.result.selected_transport;
                observation
            })
            .collect::<Vec<_>>();
        db.save_protocol_probe_bundle(&record, &observations)
            .unwrap();

        let restored = super::restore_provider_protocol_evidence(&state, provider.clone(), 200)
            .unwrap()
            .expect("one missing row must not discard another row's evidence");
        assert_eq!(restored.records.len(), 1);
        assert_eq!(restored.observations.len(), 2);
        assert_eq!(restored.receipt_ids.len(), 1);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids: restored.receipt_ids,
            },
            200,
        )
        .unwrap();
        let crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { models } =
            preview.plan
        else {
            panic!("the missing model still requires protocol evidence");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "model-b");
        assert_eq!(models[0].reason, "probe_required");
    }

    #[test]
    fn restored_receipt_model_associations_do_not_shift_when_a_profile_has_no_pair() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        db.save_provider("codex", &provider).unwrap();
        for model in ["model-a", "model-b"] {
            let record =
                provider_set_record(&provider, model, model, TransportKind::OpenAiChat, 100);
            db.save_protocol_compatibility_result(&record).unwrap();
            if model == "model-b" {
                let observations = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
                    .into_iter()
                    .map(|transport| {
                        let mut observation =
                            provider_set_record(&provider, model, model, transport, 100);
                        observation.result.selected_transport = record.result.selected_transport;
                        observation
                    })
                    .collect::<Vec<_>>();
                db.save_protocol_probe_observations(&observations).unwrap();
            }
        }
        let restored = super::restore_provider_protocol_evidence(&state, provider, 200)
            .unwrap()
            .unwrap();
        assert_eq!(restored.records.len(), 2);
        assert_eq!(restored.receipt_ids.len(), 1);
        assert_eq!(
            restored
                .receipt_models
                .get(&restored.receipt_ids[0])
                .map(String::as_str),
            Some("model-b")
        );
        let (records, _) =
            super::load_codex_provider_set_probe_receipts(&state, &restored.receipt_ids).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].target.public_model, "model-b");
    }

    #[test]
    fn stored_current_failure_blocks_metadata_only_prepare_without_receipts() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        db.save_provider("codex", &provider).unwrap();
        let mut record = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            100,
        );
        record.result.selected_transport = None;
        record.result.readiness = ProbeReadiness::Unverified;
        db.save_protocol_compatibility_result(&record).unwrap();
        let before = serde_json::to_value(db.get_all_providers("codex").unwrap()).unwrap();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids: Vec::new(),
            },
            200,
        )
        .unwrap();
        let crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { models } =
            preview.plan
        else {
            panic!("API declarations cannot erase observed current failures");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].reason, "probe_not_verified");
        assert_eq!(
            before,
            serde_json::to_value(db.get_all_providers("codex").unwrap()).unwrap()
        );
        assert_eq!(
            db.get_protocol_compatibility_result(&record.target)
                .unwrap(),
            Some(record)
        );
    }

    #[test]
    fn automatic_probe_scope_targets_only_models_without_api_protocol_declarations() {
        let mut provider = api_declared_provider(true);
        provider.settings_config["modelCatalog"]["models"][1]
            .as_object_mut()
            .unwrap()
            .remove("protocolCapability");
        let (automatic, _) = compile_preflight_candidates(
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert_eq!(automatic.len(), 1);
        assert_eq!(automatic[0].public_model, "model-b");
        let (explicit, _) = compile_preflight_candidates(
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AllEnabledModels,
        )
        .unwrap();
        assert_eq!(explicit.len(), 2);
    }

    #[test]
    fn automatic_probe_scope_skips_known_negative_api_declarations() {
        let mut provider = api_declared_provider(true);
        provider.settings_config["modelCatalog"]["models"][0]["protocolCapability"]
            ["supportsTools"] = json!(false);

        let (automatic, _) = compile_preflight_candidates(
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert!(
            automatic.is_empty(),
            "known unsupported API metadata must not open the deep-probe consent flow"
        );
    }

    #[test]
    fn automatic_probe_scope_never_readds_known_negative_failed_evidence() {
        for transient in [false, true] {
            for field in [
                "supportsTools",
                "supportsStreaming",
                "supportsToolContinuation",
            ] {
                let db = Arc::new(Database::memory().unwrap());
                let state = AppState::new(db.clone());
                let mut provider = api_declared_provider(true);
                provider.settings_config["modelCatalog"]["models"][0]["protocolCapability"]
                    [field] = json!(false);
                let now = chrono::Utc::now().timestamp();
                let mut record = provider_set_record(
                    &provider,
                    "model-a",
                    "model-a",
                    TransportKind::OpenAiResponses,
                    now,
                );
                record.result.selected_transport = None;
                record.result.readiness = ProbeReadiness::Unverified;
                if transient {
                    state
                        .remember_codex_provider_set_probe_receipt(
                            record.clone(),
                            provider_set_observations(&provider, &record),
                        )
                        .unwrap();
                } else {
                    db.save_protocol_compatibility_result(&record).unwrap();
                }
                let (automatic, _) = super::compile_preflight_candidates_with_saved_evidence(
                    &state,
                    &provider,
                    &HashMap::new(),
                    CodexProtocolProbeScope::AutomaticModels,
                )
                .unwrap();
                assert!(
                    automatic.is_empty(),
                    "{field} denial must not be reopened by failed evidence (transient={transient})"
                );
                let (explicit, _) = super::compile_preflight_candidates_with_saved_evidence(
                    &state,
                    &provider,
                    &HashMap::new(),
                    CodexProtocolProbeScope::AllEnabledModels,
                )
                .unwrap();
                assert_eq!(explicit.len(), 2, "explicit probing remains available");
            }
        }
    }

    #[test]
    fn automatic_probe_scope_reuses_current_verified_rows_and_targets_only_unresolved_rows() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let mut provider = ordinary_provider();
        provider.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"model": "model-c", "upstreamModel": "model-c"}));
        let now = chrono::Utc::now().timestamp();
        let verified = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        db.save_protocol_probe_bundle(&verified, &provider_set_observations(&provider, &verified))
            .unwrap();
        let incomplete = provider_set_record(
            &provider,
            "model-c",
            "model-c",
            TransportKind::OpenAiChat,
            now,
        );
        db.save_protocol_compatibility_result(&incomplete).unwrap();
        let automatic = |draft: &Provider| {
            super::compile_preflight_candidates_with_saved_evidence(
                &state,
                draft,
                &HashMap::new(),
                CodexProtocolProbeScope::AutomaticModels,
            )
            .unwrap()
            .0
        };
        let unresolved = automatic(&provider);
        assert_eq!(
            unresolved
                .iter()
                .map(|candidate| candidate.public_model.as_str())
                .collect::<Vec<_>>(),
            vec!["model-b", "model-c"],
            "only complete current verified rows may be removed from automatic probing"
        );
        let (explicit, _) = super::compile_preflight_candidates_with_saved_evidence(
            &state,
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AllEnabledModels,
        )
        .unwrap();
        assert_eq!(explicit.len(), 3);

        let mut changed_endpoint = provider.clone();
        changed_endpoint.settings_config["baseUrl"] = json!("https://changed.example.test/v1");
        assert_eq!(automatic(&changed_endpoint).len(), 3);
        let mut changed_key = provider.clone();
        changed_key.settings_config["auth"]["OPENAI_API_KEY"] = json!("redacted-rotated-key");
        assert_eq!(automatic(&changed_key).len(), 3);
        let mut expired = verified.clone();
        expired.expires_at = now - 1;
        db.save_protocol_compatibility_result(&expired).unwrap();
        assert_eq!(automatic(&provider).len(), 3);
        let mut failed = verified;
        failed.result.selected_transport = None;
        failed.result.readiness = ProbeReadiness::Unverified;
        db.save_protocol_compatibility_result(&failed).unwrap();
        assert_eq!(automatic(&provider).len(), 3);
    }

    #[test]
    fn automatic_probe_scope_includes_current_failed_declarations_for_fallback() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        db.save_provider("codex", &provider).unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut record = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        record.result.selected_transport = None;
        record.result.readiness = ProbeReadiness::Unverified;
        db.save_protocol_compatibility_result(&record).unwrap();

        let (candidates, is_router) = super::compile_preflight_candidates_with_saved_evidence(
            &state,
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert!(!is_router);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].public_model, "model-a");

        let mut manual = provider;
        manual.meta.as_mut().unwrap().codex_protocol_mode = Some(CodexProtocolMode::Manual);
        let (candidates, _) = super::compile_preflight_candidates_with_saved_evidence(
            &state,
            &manual,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert!(
            candidates.is_empty(),
            "whole-provider manual intent remains explicit"
        );
    }

    #[tokio::test]
    async fn transient_failed_api_probe_blocks_receiptless_save_and_only_retries_its_model() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        let candidate = crate::protocol_compatibility::compile_provider_probe_candidate_for_model(
            &provider,
            "model-a".to_string(),
            "model-a".to_string(),
        )
        .unwrap();
        let batch = run_candidate_batch_with_observations(vec![candidate], |_| async {
            Ok(ProtocolCompatibilityProbeResult {
                selected_transport: None,
                readiness: ProbeReadiness::Unverified,
                branches: Vec::new(),
            })
        })
        .await
        .unwrap();
        let receipt_ids =
            remember_candidate_batch_receipts(&state, &batch.records, &batch.observations).unwrap();
        let (retry, _) = super::compile_preflight_candidates_with_saved_evidence(
            &state,
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].public_model, "model-a");

        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            chrono::Utc::now().timestamp(),
        )
        .unwrap();
        let crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { models } =
            preview.plan
        else {
            panic!("an unsaved current failure must not be hidden by API metadata");
        };
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "model-a");
        assert_eq!(models[0].reason, "probe_not_verified");
        let restored = super::restore_provider_protocol_evidence(
            &state,
            provider.clone(),
            chrono::Utc::now().timestamp(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(restored.records, batch.records);
        assert_eq!(restored.observations, batch.observations);
        assert_eq!(
            super::load_codex_provider_set_probe_receipts(&state, &receipt_ids)
                .unwrap()
                .0,
            batch.records,
            "reading failure evidence must not consume its receipt"
        );
        assert!(db.get_all_providers("codex").unwrap().is_empty());
        assert!(db
            .list_protocol_compatibility_profiles("provider-a")
            .unwrap()
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .unwrap()
            .is_empty());

        let mut rotated = provider;
        rotated.settings_config["auth"]["OPENAI_API_KEY"] = json!("rotated-test-key");
        let (retry, _) = super::compile_preflight_candidates_with_saved_evidence(
            &state,
            &rotated,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .unwrap();
        assert!(
            retry.is_empty(),
            "a receipt from old credentials is not current evidence"
        );
    }

    #[test]
    fn unsupplied_transient_verified_receipt_is_not_automatic_transaction_proof() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = api_declared_provider(true);
        let record = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            chrono::Utc::now().timestamp(),
        );
        let receipt_id = remember_provider_set_receipt(&state, record);
        let restored = super::collect_saved_provider_protocol_evidence(
            &state,
            provider.clone(),
            chrono::Utc::now().timestamp(),
        )
        .unwrap()
        .unwrap();
        assert!(restored.records.is_empty());
        assert!(restored.observations.is_empty());
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids: Vec::new(),
            },
            chrono::Utc::now().timestamp(),
        )
        .unwrap();
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiChat
            }
        ));
        assert!(db.get_all_providers("codex").unwrap().is_empty());
        assert!(state
            .get_codex_provider_set_probe_receipts(&[receipt_id])
            .is_ok());
    }

    #[test]
    fn restore_saved_evidence_preserves_lifetime_and_reissues_committable_receipts() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        db.save_provider("codex", &provider).unwrap();
        for model in ["model-a", "model-b"] {
            let record =
                provider_set_record(&provider, model, model, TransportKind::OpenAiResponses, 100);
            let observations = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
                .into_iter()
                .map(|transport| {
                    let mut observation =
                        provider_set_record(&provider, model, model, transport, 100);
                    observation.result.selected_transport = record.result.selected_transport;
                    observation
                })
                .collect::<Vec<_>>();
            db.save_protocol_probe_bundle(&record, &observations)
                .unwrap();
        }
        let restored = super::restore_provider_protocol_evidence(&state, provider.clone(), 200)
            .unwrap()
            .unwrap();
        assert_eq!(restored.records.len(), 2);
        assert_eq!(restored.observations.len(), 4);
        assert_eq!(restored.records[0].tested_at, 100);
        assert_eq!(restored.records[0].expires_at, 700);
        let (records, observations) =
            super::load_codex_provider_set_probe_receipts(&state, &restored.receipt_ids).unwrap();
        assert_eq!(records, restored.records);
        assert_eq!(observations, restored.observations);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: restored.receipt_ids,
            },
            200,
        )
        .unwrap();
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single { .. }
        ));
        assert_eq!(
            db.get_protocol_compatibility_result(&records[0].target)
                .unwrap()
                .unwrap()
                .expires_at,
            700
        );
        assert!(
            super::restore_provider_protocol_evidence(&state, provider.clone(), 701)
                .unwrap()
                .is_none()
        );
        let mut changed = provider.clone();
        changed.settings_config["auth"]["OPENAI_API_KEY"] = json!("rotated");
        assert!(
            super::restore_provider_protocol_evidence(&state, changed, 200)
                .unwrap()
                .is_none()
        );
        let mut renamed = provider;
        renamed.name = "Renamed source".to_string();
        assert!(
            super::restore_provider_protocol_evidence(&state, renamed, 200)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn provider_set_prepare_with_mixed_verified_receipts_is_zero_write() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                100,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiChat,
                100,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();

        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids,
            },
            150,
        )
        .expect("prepare mixed Provider Set");

        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Split { .. }
        ));
        assert_eq!(preview.responses_models, vec!["model-a"]);
        assert_eq!(preview.chat_models, vec!["model-b"]);
        assert!(db
            .get_all_providers("codex")
            .expect("read providers")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after prepare")
            .is_empty());
    }

    #[test]
    fn saved_split_source_can_restore_committed_evidence_without_reprobing() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            ("model-a", TransportKind::OpenAiResponses),
            ("model-b", TransportKind::OpenAiChat),
        ]
        .into_iter()
        .map(|(model, transport)| {
            let record = provider_set_record(&provider, model, model, transport, now);
            let observations = [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
                .into_iter()
                .map(|branch| {
                    let mut observation = provider_set_record(&provider, model, model, branch, now);
                    observation.result.selected_transport = Some(transport);
                    observation
                })
                .collect();
            state
                .remember_codex_provider_set_probe_receipt(record, observations)
                .unwrap()
        })
        .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .unwrap();
        let outcome = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .unwrap();
        let logical = outcome.snapshot.logical_provider;
        let restored =
            super::restore_provider_protocol_evidence(&state, logical.clone(), now).unwrap();
        assert!(restored.is_some(), "saved split evidence must be reusable");
        let restored = restored.unwrap();
        assert_eq!(restored.records.len(), 2);
        assert!(restored
            .records
            .iter()
            .all(|record| record.tested_at == now && record.expires_at == now + 600));
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: logical.clone(),
                receipt_ids: restored.receipt_ids.clone(),
            },
            now,
        )
        .unwrap();
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Split { .. }
        ));
        // An edited Router references the logical source until the batch planner
        // expands it. The persisted facade's catalog is not that candidate view.
        let mut router = router_provider(&logical.id);
        router.settings_config["codexRouting"]["routes"][0]["modelSelection"] =
            json!({"mode": "include", "models": ["model-a", "model-b"]});
        router.settings_config["codexRouting"]["subagentVersion"] = json!("v2");
        router.settings_config["codexRouting"]["subagentV2"] = json!({
            "schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {}
        });
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider: logical.clone(),
            receipt_ids: restored.receipt_ids,
        }];
        let before = serde_json::to_value(db.get_all_providers("codex").unwrap()).unwrap();
        let (prepared, _) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("validate Sub-Agent against the expanded batch, not persisted facade");
        assert!(!prepared.blocked);
        assert_eq!(
            prepared.router.settings_config["codexRouting"]["routes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        router.settings_config["codexRouting"]["subagentV2"]["schemaVersion"] = json!(999);
        assert!(
            prepare_codex_provider_set_batch_internal(
                &state,
                PrepareCodexProviderSetBatchRequest { sources, router },
                now,
            )
            .is_err(),
            "deferred validation must still reject invalid Sub-Agent storage"
        );
        assert_eq!(
            before,
            serde_json::to_value(db.get_all_providers("codex").unwrap()).unwrap()
        );
        let mut changed = logical;
        changed.settings_config["auth"]["OPENAI_API_KEY"] = json!("rotated");
        assert!(
            super::restore_provider_protocol_evidence(&state, changed, now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn duplicate_logical_targets_keep_their_own_observation_pair() {
        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        let provider = ordinary_provider();
        let first = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            100,
        );
        let mut second = first.clone();
        second.tested_at = 101;
        second.expires_at = 701;
        let observations_for = |record: &ProtocolCompatibilityRecord| {
            [TransportKind::OpenAiResponses, TransportKind::OpenAiChat]
                .into_iter()
                .map(|transport| {
                    let mut observation = record.clone();
                    observation.target.transport = transport;
                    observation
                })
                .collect::<Vec<_>>()
        };
        let records = vec![first.clone(), second.clone()];
        let observations = observations_for(&first)
            .into_iter()
            .chain(observations_for(&second))
            .collect::<Vec<_>>();

        let receipt_ids = remember_candidate_batch_receipts(&state, &records, &observations)
            .expect("remember duplicate logical target receipts");
        let bundles = state
            .get_codex_provider_set_probe_receipts(&receipt_ids)
            .expect("read duplicate logical target receipts");

        assert_eq!(bundles.len(), 2);
        assert_eq!(bundles[0].record.tested_at, 100);
        assert!(bundles[0]
            .observations
            .iter()
            .all(|observation| observation.tested_at == 100));
        assert_eq!(bundles[1].record.tested_at, 101);
        assert!(bundles[1]
            .observations
            .iter()
            .all(|observation| observation.tested_at == 101));
    }

    #[test]
    fn provider_set_prepare_rejects_receipt_bound_to_another_provider() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let mut foreign = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            100,
        );
        foreign.target.provider_id = "another-provider".to_string();
        let receipt_ids = vec![
            remember_provider_set_receipt(&state, foreign),
            remember_provider_set_receipt(
                &state,
                provider_set_record(
                    &provider,
                    "model-b",
                    "model-b",
                    TransportKind::OpenAiResponses,
                    100,
                ),
            ),
        ];

        let error = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids,
            },
            150,
        )
        .expect_err("a receipt from another Provider must not authorize this draft");

        assert!(error.contains("codex_provider_set_probe_target_mismatch"));
        assert!(db
            .get_all_providers("codex")
            .expect("read providers")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after rejected intent")
            .is_empty());
    }

    #[test]
    fn mixed_provider_set_accepts_the_automatic_plan_in_one_atomic_commit() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiChat,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .expect("prepare mixed Provider Set");

        let outcome = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .expect("commit the automatic Split plan without a second confirmation");

        assert_eq!(
            outcome.snapshot.adaptation.persistence,
            crate::commands::provider::CodexProviderPersistence::Split
        );
        assert_eq!(
            outcome.snapshot.adaptation.effective_transport,
            Some(crate::commands::provider::CodexEffectiveTransport::Mixed)
        );
        assert_eq!(outcome.snapshot.adaptation.models.len(), 2);

        let providers = db
            .get_all_providers("codex")
            .expect("read committed Provider Set");
        assert!(providers.iter().any(|(id, _)| id == "provider-a"));
        assert!(providers
            .iter()
            .any(|(id, _)| id == "provider-a--ccsm-responses"));
        assert!(providers
            .iter()
            .any(|(id, _)| id == "provider-a--ccsm-chat"));
        assert_eq!(
            db.get_current_provider("codex")
                .expect("read current Provider"),
            Some("provider-a".to_string())
        );
        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read committed observations")
                .len(),
            4
        );
        let consumed = match state.get_codex_provider_set_probe_receipts(&receipt_ids) {
            Ok(_) => panic!("successful commit must consume every receipt"),
            Err(error) => error,
        };
        assert!(consumed.contains("codex_provider_set_probe_required"));
    }

    #[test]
    fn manual_per_model_override_prepares_a_split_with_receipts_only_for_auto_models() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db);
        let mut provider = ordinary_provider();
        let meta = provider.meta.get_or_insert_with(ProviderMeta::default);
        meta.codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        meta.codex_protocol_overrides.insert(
            "model-b".to_string(),
            crate::provider::CodexProtocolOverride::OpenaiChat,
        );
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = vec![remember_provider_set_receipt(
            &state,
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
        )];

        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider,
                receipt_ids,
            },
            now,
        )
        .expect("prepare mixed automatic/manual Provider Set");

        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Split { .. }
        ));
        assert_eq!(preview.responses_models, vec!["model-a"]);
        assert_eq!(preview.chat_models, vec!["model-b"]);
    }

    #[test]
    fn wizard_batch_uses_the_same_per_model_manual_override_planner() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db);
        let mut provider = ordinary_provider();
        let meta = provider.meta.get_or_insert_with(ProviderMeta::default);
        meta.codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        meta.codex_protocol_overrides.insert(
            "model-b".to_string(),
            crate::provider::CodexProtocolOverride::OpenaiChat,
        );
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = vec![remember_provider_set_receipt(
            &state,
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
        )];

        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: vec![CodexProviderSetBatchSourceRequest {
                    provider,
                    receipt_ids,
                }],
                router: router_provider("provider-a"),
            },
            now,
        )
        .expect("prepare wizard batch with mixed automatic/manual selection");

        assert!(matches!(
            preview.source_previews[0].plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Split { .. }
        ));
        assert_eq!(preview.source_previews[0].responses_models, vec!["model-a"]);
        assert_eq!(preview.source_previews[0].chat_models, vec!["model-b"]);
    }

    #[test]
    fn provider_set_commit_rejects_receipts_claimed_by_another_commit() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = ["model-a", "model-b"]
            .into_iter()
            .map(|model| {
                remember_provider_set_receipt(
                    &state,
                    provider_set_record(
                        &provider,
                        model,
                        model,
                        TransportKind::OpenAiResponses,
                        now,
                    ),
                )
            })
            .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .expect("prepare Provider Set");
        let competing_claim = state
            .claim_codex_provider_set_probe_receipts(&receipt_ids)
            .expect("simulate another commit holding the receipts");

        let conflict = match commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest.clone(),
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("a conflicting commit must not publish"),
        ) {
            Ok(_) => panic!("a second commit must not reuse an in-flight receipt claim"),
            Err(error) => error,
        };
        assert!(conflict.contains("codex_provider_set_probe_receipt_in_use"));
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers after conflict")
            .is_empty());

        drop(competing_claim);
        commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("a Single Provider has no Router projection"),
        )
        .expect("released claim allows the original commit to retry");
    }

    #[test]
    fn provider_set_projection_failure_keeps_database_commit_and_consumes_receipts() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let router = router_provider(&provider.id);
        db.save_provider("codex", &provider)
            .expect("seed source Provider before its dependent Router");
        db.save_provider("codex", &router)
            .expect("seed dependent Router");
        db.set_current_provider("codex", &router.id)
            .expect("activate dependent Router");
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiChat,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .expect("prepare Provider Set with dependent Router");

        let outcome = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| Err("injected projection failure".to_string()),
        )
        .expect("derived projection failure must not report the database commit as rolled back");

        assert_eq!(
            outcome.status,
            CodexProviderSetCommitStatus::CommittedWithProjectionError
        );
        assert_eq!(
            outcome.projection_error_code.as_deref(),
            Some("codex_provider_set_live_projection_failed")
        );
        assert!(db
            .get_provider_by_id("provider-a", "codex")
            .expect("read committed facade")
            .is_some());
        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read committed observations")
                .len(),
            4
        );
        let consumed = match state.get_codex_provider_set_probe_receipts(&receipt_ids) {
            Ok(_) => panic!("committed database state must consume the receipt claim"),
            Err(error) => error,
        };
        assert!(consumed.contains("codex_provider_set_probe_required"));
    }

    #[test]
    fn provider_set_database_failure_rolls_back_observations_and_keeps_receipts_for_retry() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiResponses,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .expect("prepare single-protocol Provider Set");
        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch(
                "CREATE TRIGGER fail_provider_set_commit
                 BEFORE INSERT ON providers
                 WHEN NEW.id = 'provider-a'
                 BEGIN
                   SELECT RAISE(ABORT, 'injected Provider Set commit failure');
                 END;",
            )
            .expect("install Provider Set failure trigger");
        }

        let failed = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest.clone(),
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("a failed database transaction must not publish"),
        )
        .expect_err("injected database failure must abort Provider Set commit");

        assert!(failed.contains("injected Provider Set commit failure"));
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers after failed commit")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after failed commit")
            .is_empty());
        assert_eq!(
            state
                .get_codex_provider_set_probe_receipts(&receipt_ids)
                .expect("failed commit retains retry receipts")
                .len(),
            2
        );

        {
            let conn = db.conn.lock().expect("lock database");
            conn.execute_batch("DROP TRIGGER fail_provider_set_commit;")
                .expect("remove Provider Set failure trigger");
        }
        commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .expect("retry succeeds with the original receipts");

        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read observations after retry")
                .len(),
            4
        );
        let consumed = match state.get_codex_provider_set_probe_receipts(&receipt_ids) {
            Ok(_) => panic!("successful retry must consume every receipt"),
            Err(error) => error,
        };
        assert!(consumed.contains("codex_provider_set_probe_required"));
    }

    #[test]
    fn wizard_can_prepare_only_retained_verified_models_without_reprobing() {
        let db = Arc::new(Database::memory().unwrap());
        let state = AppState::new(db.clone());
        let mut provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt = remember_provider_set_receipt(
            &state,
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
        );
        provider.settings_config["modelCatalog"]["models"][1]["enabled"] = json!(false);
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: vec![CodexProviderSetBatchSourceRequest {
                    provider,
                    receipt_ids: vec![receipt],
                }],
                router: router_provider("provider-a"),
            },
            now,
        )
        .unwrap();
        assert!(!preview.blocked);
        assert_eq!(preview.source_previews[0].responses_models, vec!["model-a"]);
        assert!(
            db.get_all_providers("codex").unwrap().is_empty(),
            "selection is still a draft until explicit commit"
        );
    }

    #[test]
    fn single_provider_set_commit_waits_for_batch_commit_to_finish() {
        use std::{sync::mpsc, thread, time::Duration};

        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        let now = chrono::Utc::now().timestamp();
        let mut source = ordinary_provider();
        source.category = Some("official".to_string());
        let router = router_provider(&source.id);
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider: source,
            receipt_ids: Vec::new(),
        }];
        let (_, batch_preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("prepare batch");
        let (publishing, batch_is_publishing) = mpsc::channel();
        let (finish_batch, batch_may_finish) = mpsc::channel();
        let (single_started, single_is_running) = mpsc::channel();
        let (single_finished, single_outcome) = mpsc::channel();

        thread::scope(|scope| {
            let batch_state = state.clone();
            let batch = scope.spawn(move || {
                commit_codex_provider_set_batch_internal_with_publisher(
                    &batch_state,
                    CommitCodexProviderSetBatchRequest {
                        sources,
                        router,
                        digest: batch_preview.digest,
                        intent: CodexProviderSetCommitIntent::AcceptAuto,
                    },
                    now,
                    |artifact| {
                        publishing.send(()).expect("notify batch publication");
                        batch_may_finish
                            .recv_timeout(Duration::from_secs(5))
                            .expect("release batch publisher");
                        Ok(
                            crate::codex_multirouter::projection::ProjectionReadBack::verified(
                                artifact.dependency_fingerprint.clone(),
                            ),
                        )
                    },
                )
            });
            batch_is_publishing
                .recv_timeout(Duration::from_secs(5))
                .expect("batch reached publisher");

            let mut provider = ordinary_provider();
            provider.id = "provider-b".to_string();
            provider.meta.as_mut().unwrap().codex_protocol_mode = Some(CodexProtocolMode::Manual);
            let preview = prepare_codex_provider_set_internal(
                &state,
                PrepareCodexProviderSetRequest {
                    provider: provider.clone(),
                    receipt_ids: Vec::new(),
                },
                now,
            )
            .expect("prepare single provider set");
            let single_state = state.clone();
            scope.spawn(move || {
                single_started.send(()).expect("notify single commit start");
                let outcome = super::commit_codex_provider_set_with_publisher_and_sync(
                    &single_state,
                    CommitCodexProviderSetRequest {
                        provider,
                        receipt_ids: Vec::new(),
                        digest: preview.digest,
                        intent: CodexProviderSetCommitIntent::ConfirmManual,
                    },
                    |_| panic!("independent single provider has no router projection"),
                    |_| Ok(()),
                );
                single_finished.send(outcome).expect("report single commit");
            });
            single_is_running
                .recv_timeout(Duration::from_secs(5))
                .expect("single commit started");
            let overlapping = single_outcome.recv_timeout(Duration::from_millis(250));
            finish_batch.send(()).expect("release batch");

            batch.join().expect("join batch").expect("commit batch");
            assert!(
                matches!(overlapping, Err(mpsc::RecvTimeoutError::Timeout)),
                "single commit finished while batch was publishing"
            );
            single_outcome
                .recv_timeout(Duration::from_secs(5))
                .expect("single resumed after batch")
                .expect("commit single provider set");
        });
    }

    #[test]
    fn single_provider_set_commit_waits_for_codex_switch_before_writing() {
        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        let mut provider = ordinary_provider();
        provider.meta.as_mut().unwrap().codex_protocol_mode = Some(CodexProtocolMode::Manual);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            chrono::Utc::now().timestamp(),
        )
        .expect("prepare single provider set");

        assert_provider_set_waits_for_codex_switch(&state, || {
            super::commit_codex_provider_set_with_publisher_and_sync(
                &state,
                CommitCodexProviderSetRequest {
                    provider,
                    receipt_ids: Vec::new(),
                    digest: preview.digest,
                    intent: CodexProviderSetCommitIntent::ConfirmManual,
                },
                |_| panic!("independent single Provider has no router projection"),
                |_| {
                    assert!(crate::services::provider::block_on_tauri_runtime(
                        state.proxy_service.is_switch_in_progress_for_app("codex")
                    ));
                    Ok(())
                },
            )
            .map(|_| ())
        });
    }

    #[test]
    fn batch_provider_set_commit_waits_for_codex_switch_before_writing() {
        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        let mut provider = ordinary_provider();
        provider.category = Some("official".to_string());
        let router = router_provider(&provider.id);
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider,
            receipt_ids: Vec::new(),
        }];
        let now = chrono::Utc::now().timestamp();
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("prepare batch");

        assert_provider_set_waits_for_codex_switch(&state, || {
            commit_codex_provider_set_batch_internal_with_publisher(
                &state,
                CommitCodexProviderSetBatchRequest {
                    sources,
                    router,
                    digest: preview.digest,
                    intent: CodexProviderSetCommitIntent::AcceptAuto,
                },
                now,
                |artifact| {
                    assert!(crate::services::provider::block_on_tauri_runtime(
                        state.proxy_service.is_switch_in_progress_for_app("codex")
                    ));
                    Ok(
                        crate::codex_multirouter::projection::ProjectionReadBack::verified(
                            artifact.dependency_fingerprint.clone(),
                        ),
                    )
                },
            )
            .map(|_| ())
        });
    }

    #[test]
    #[serial_test::serial]
    fn batch_provider_set_sync_targets_a_current_source_provider() {
        let _test_home = crate::config::TestHomeGuard::new();
        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        state
            .db
            .save_provider(AppType::Codex.as_str(), &ordinary_provider())
            .expect("seed source provider");
        state
            .db
            .set_current_provider(AppType::Codex.as_str(), "provider-a")
            .expect("seed current source provider");
        let mut status = CodexProviderSetCommitStatus::Committed;
        let mut error_code = None;

        sync_current_provider_after_codex_provider_set_commit_for_sources(
            &state,
            ["provider-a", "provider-b"],
            false,
            &mut status,
            &mut error_code,
        )
        .expect("sync current source provider");

        assert_eq!(
            crate::settings::get_current_provider(&AppType::Codex).as_deref(),
            Some("provider-a")
        );
        assert_eq!(status, CodexProviderSetCommitStatus::Committed);
        assert_eq!(error_code, None);
    }

    fn assert_provider_set_waits_for_codex_switch(
        state: &AppState,
        commit: impl FnOnce() -> Result<(), String> + Send,
    ) {
        use std::{sync::mpsc, thread, time::Duration};

        thread::scope(|scope| {
            let switch_guard = crate::services::ProviderService::lock_codex_provider_switch(state);
            let (commit_started, started) = mpsc::sync_channel(0);
            let (commit_finished, finished) = mpsc::channel();
            scope.spawn(move || {
                commit_started.send(()).expect("notify commit start");
                commit_finished
                    .send(commit())
                    .expect("report commit result");
            });

            let start = started.recv_timeout(Duration::from_secs(5));
            let before_switch = finished.recv_timeout(Duration::from_millis(250));
            let saved_before_switch = state.db.get_all_providers("codex");
            drop(switch_guard);

            start.expect("commit started");
            assert!(
                saved_before_switch
                    .expect("read Providers before releasing switch lock")
                    .is_empty(),
                "Provider Set changed the database during a Codex switch"
            );
            assert!(matches!(
                before_switch,
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            finished
                .recv_timeout(Duration::from_secs(5))
                .expect("commit resumed after the switch")
                .expect("commit Provider Set");
            assert!(!state.db.get_all_providers("codex").unwrap().is_empty());
        });
    }

    #[test]
    fn wizard_batch_prepare_is_zero_write_and_commit_persists_sources_and_router_once() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiChat,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider: provider.clone(),
            receipt_ids: receipt_ids.clone(),
        }];
        let router = router_provider("provider-a");
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("prepare batch");

        assert!(db
            .get_all_providers("codex")
            .expect("read providers after prepare")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read wizard observations after prepare")
            .is_empty());

        let outcome = commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources,
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                assert!(crate::services::provider::block_on_tauri_runtime(
                    state
                        .proxy_service
                        .is_switch_in_progress_for_app(crate::app_config::AppType::Codex.as_str())
                ));
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .expect("commit batch");

        assert_eq!(outcome.router.id, "router-provider");
        let response = serde_json::to_value(&outcome).unwrap();
        assert_eq!(
            response["editorRouter"]["settingsConfig"]["codexRouting"]["routes"][0]
                ["targetProviderId"],
            "provider-a"
        );
        assert_eq!(outcome.source_snapshots.len(), 1);
        assert_eq!(
            outcome.source_snapshots[0].adaptation.persistence,
            crate::commands::provider::CodexProviderPersistence::Split
        );
        let providers = db.get_all_providers("codex").expect("read committed batch");
        for expected in [
            "provider-a",
            "provider-a--ccsm-responses",
            "provider-a--ccsm-chat",
            "router-provider",
        ] {
            assert!(providers.contains_key(expected), "missing {expected}");
        }
        let routes = providers["router-provider"].settings_config["codexRouting"]["routes"]
            .as_array()
            .expect("routes");
        assert_eq!(routes.len(), 2);
        assert!(routes
            .iter()
            .all(|route| route["targetProviderId"] != "provider-a"));
        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read wizard observations")
                .len(),
            4
        );
    }

    #[test]
    fn wizard_batch_projection_failure_keeps_database_commit_and_consumes_receipts() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let router = router_provider("provider-a");
        db.save_provider("codex", &provider)
            .expect("seed source Provider before editing the active Router");
        db.save_provider("codex", &router)
            .expect("seed active Router before the wizard batch edit");
        db.set_current_provider("codex", &router.id)
            .expect("activate Router before the wizard batch edit");
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiChat,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider,
            receipt_ids: receipt_ids.clone(),
        }];
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("prepare batch with an active Router projection");

        let outcome = commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources,
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| Err("injected projection failure".to_string()),
        )
        .expect("derived projection failure must not report the database commit as rolled back");

        assert_eq!(
            outcome.status,
            CodexProviderSetCommitStatus::CommittedWithProjectionError
        );
        assert_eq!(
            outcome.projection_error_code.as_deref(),
            Some("codex_provider_set_live_projection_failed")
        );
        assert!(db
            .get_provider_by_id("router-provider", "codex")
            .expect("read committed Router")
            .is_some());
        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read committed wizard observations")
                .len(),
            4
        );
        let consumed = match state.get_codex_provider_set_probe_receipts(&receipt_ids) {
            Ok(_) => panic!("committed batch must consume every receipt"),
            Err(error) => error,
        };
        assert!(consumed.contains("codex_provider_set_probe_required"));
    }

    #[test]
    fn wizard_batch_commit_rejects_receipts_claimed_by_another_commit() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = ["model-a", "model-b"]
            .into_iter()
            .map(|model| {
                remember_provider_set_receipt(
                    &state,
                    provider_set_record(
                        &provider,
                        model,
                        model,
                        TransportKind::OpenAiResponses,
                        now,
                    ),
                )
            })
            .collect::<Vec<_>>();
        let sources = vec![CodexProviderSetBatchSourceRequest {
            provider,
            receipt_ids: receipt_ids.clone(),
        }];
        let router = router_provider("provider-a");
        let (_, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
            },
            now,
        )
        .expect("prepare wizard batch");
        let competing_claim = state
            .claim_codex_provider_set_probe_receipts(&receipt_ids)
            .expect("simulate another wizard commit holding the receipts");

        let conflict = match commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources: sources.clone(),
                router: router.clone(),
                digest: preview.digest.clone(),
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("a conflicting wizard commit must not publish"),
        ) {
            Ok(_) => panic!("a second wizard commit must not reuse in-flight receipts"),
            Err(error) => error,
        };
        assert!(conflict.contains("codex_provider_set_probe_receipt_in_use"));
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers after wizard conflict")
            .is_empty());

        drop(competing_claim);
        commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources,
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |artifact| {
                Ok(
                    crate::codex_multirouter::projection::ProjectionReadBack::verified(
                        artifact.dependency_fingerprint.clone(),
                    ),
                )
            },
        )
        .expect("released claim allows the wizard commit to retry");
    }

    #[test]
    fn wizard_batch_commits_official_and_managed_sources_without_probe_receipts() {
        for (provider_id, configure) in [
            ("official-source", "official"),
            ("managed-source", "managed"),
        ] {
            let db = Arc::new(Database::memory().expect("memory database"));
            let state = AppState::new(db.clone());
            let mut provider = ordinary_provider();
            provider.id = provider_id.to_string();
            provider.name = provider_id.to_string();
            if configure == "official" {
                provider.category = Some("official".to_string());
            } else {
                provider
                    .meta
                    .get_or_insert_with(ProviderMeta::default)
                    .provider_type = Some("codex_oauth".to_string());
            }
            let mut router = router_provider(provider_id);
            router.id = format!("router-{provider_id}");
            let sources = vec![CodexProviderSetBatchSourceRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            }];
            let now = chrono::Utc::now().timestamp();

            let (_, preview) = prepare_codex_provider_set_batch_internal(
                &state,
                PrepareCodexProviderSetBatchRequest {
                    sources: sources.clone(),
                    router: router.clone(),
                },
                now,
            )
            .expect("fixed Responses sources do not require probe receipts");

            assert!(!preview.blocked);
            assert!(matches!(
                preview.source_previews[0].plan,
                crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                    transport: TransportKind::OpenAiResponses
                }
            ));
            assert!(db
                .get_all_providers("codex")
                .expect("prepare is zero-write")
                .is_empty());

            commit_codex_provider_set_batch_internal_with_publisher(
                &state,
                CommitCodexProviderSetBatchRequest {
                    sources,
                    router: router.clone(),
                    digest: preview.digest,
                    intent: CodexProviderSetCommitIntent::AcceptAuto,
                },
                now,
                |artifact| {
                    Ok(
                        crate::codex_multirouter::projection::ProjectionReadBack::verified(
                            artifact.dependency_fingerprint.clone(),
                        ),
                    )
                },
            )
            .expect("commit source and router atomically");

            let saved = db
                .get_all_providers("codex")
                .expect("read committed Providers");
            assert!(saved.contains_key(provider_id));
            assert!(saved.contains_key(&router.id));
        }
    }

    #[test]
    fn wizard_batch_returns_structured_blocked_source_without_a_transaction() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();
        let verified = provider_set_record(
            &provider,
            "model-a",
            "model-a",
            TransportKind::OpenAiResponses,
            now,
        );
        let mut partial = provider_set_record(
            &provider,
            "model-b",
            "model-b",
            TransportKind::OpenAiChat,
            now,
        );
        partial.result.readiness = ProbeReadiness::Partial;
        let receipt_ids = [verified, partial]
            .into_iter()
            .map(|record| remember_provider_set_receipt(&state, record))
            .collect::<Vec<_>>();
        let router = router_provider("provider-a");

        let (prepared, preview) = prepare_codex_provider_set_batch_internal(
            &state,
            PrepareCodexProviderSetBatchRequest {
                sources: vec![CodexProviderSetBatchSourceRequest {
                    provider: provider.clone(),
                    receipt_ids: receipt_ids.clone(),
                }],
                router: router.clone(),
            },
            now,
        )
        .expect("blocked is a structured preview, not a partial commit");

        assert!(preview.blocked);
        assert!(prepared.transaction.is_none());
        assert!(matches!(
            preview.source_previews[0].plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Blocked { .. }
        ));
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after blocked prepare")
            .is_empty());

        let blocked = commit_codex_provider_set_batch_internal_with_publisher(
            &state,
            CommitCodexProviderSetBatchRequest {
                sources: vec![CodexProviderSetBatchSourceRequest {
                    provider,
                    receipt_ids: receipt_ids.clone(),
                }],
                router,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("blocked batch must not publish"),
        )
        .expect_err("blocked batch must not commit");
        assert!(blocked.contains("codex_provider_set_batch_blocked"));
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers after blocked commit")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after blocked commit")
            .is_empty());
        assert_eq!(
            state
                .get_codex_provider_set_probe_receipts(&receipt_ids)
                .expect("blocked or cancelled flow retains unconsumed receipts")
                .len(),
            2
        );
    }

    #[test]
    fn unverified_single_provider_save_requires_manual_protocol_and_writes_no_evidence() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let mut provider = ordinary_provider();
        let now = chrono::Utc::now().timestamp();

        let automatic_error = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            now,
        )
        .expect_err("automatic mode without evidence must remain protected");
        assert!(automatic_error.contains("codex_provider_set_probe_required"));

        provider
            .meta
            .get_or_insert_with(ProviderMeta::default)
            .codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            now,
        )
        .expect("explicit manual mode may save the declared Provider protocol");
        let outcome = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: Vec::new(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::ConfirmManual,
            },
            now,
            |_| panic!("a Single manual Provider has no Router projection"),
        )
        .expect("commit unverified manual Provider");

        assert!(matches!(
            outcome.preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiResponses
            }
        ));
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations")
            .is_empty());
        assert!(db
            .list_protocol_compatibility_profiles("provider-a")
            .expect("read profiles")
            .is_empty());
    }

    #[test]
    fn unverified_manual_provider_set_persists_grouped_credentials_atomically() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let mut provider = ordinary_provider();
        provider.settings_config["codexApiKeyGroupMode"] = json!("isolated");
        provider.settings_config["codexApiKeyGroups"] = json!([{
            "id": "deepseek-flash",
            "strategy": "fixed",
            "apiKeys": ["group-secret"],
            "models": ["deepseek-v4.1-flash"]
        }]);
        provider.settings_config["modelCatalog"] = json!({"models": [
            {
                "model": "deepseek-v4.1-flash",
                "upstreamModel": "deepseek-v4.1-flash"
            },
            {
                "model": "deepseek-v4.1-flash--ccg-deepseek-flash",
                "upstreamModel": "deepseek-v4.1-flash",
                "apiKeyGroupId": "deepseek-flash",
                "apiKeyGroupGenerated": true
            }
        ]});
        provider
            .meta
            .get_or_insert_with(ProviderMeta::default)
            .codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        let now = chrono::Utc::now().timestamp();

        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: Vec::new(),
            },
            now,
        )
        .expect("prepare grouped manual Provider Set without probe evidence");
        commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids: Vec::new(),
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::ConfirmManual,
            },
            now,
            |_| panic!("a Single manual Provider has no Router projection"),
        )
        .expect("commit grouped manual Provider Set");

        let saved = db
            .get_provider_by_id("provider-a", "codex")
            .expect("read committed Provider")
            .expect("committed Provider exists");
        assert_eq!(saved.settings_config["codexApiKeyGroupMode"], "isolated");
        assert_eq!(
            saved.settings_config["codexApiKeyGroups"][0]["id"],
            "deepseek-flash"
        );
        assert_eq!(
            saved.settings_config["modelCatalog"]["models"][1]["apiKeyGroupId"],
            "deepseek-flash"
        );
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations")
            .is_empty());
    }

    #[test]
    fn manual_provider_set_requires_explicit_whole_provider_intent() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let mut provider = ordinary_provider();
        provider
            .meta
            .get_or_insert_with(ProviderMeta::default)
            .codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        for model in provider.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .expect("catalog models")
        {
            model
                .as_object_mut()
                .expect("catalog model")
                .remove("apiFormat");
        }
        let now = chrono::Utc::now().timestamp();
        let receipt_ids = [
            provider_set_record(
                &provider,
                "model-a",
                "model-a",
                TransportKind::OpenAiResponses,
                now,
            ),
            provider_set_record(
                &provider,
                "model-b",
                "model-b",
                TransportKind::OpenAiResponses,
                now,
            ),
        ]
        .into_iter()
        .map(|record| remember_provider_set_receipt(&state, record))
        .collect::<Vec<_>>();
        let preview = prepare_codex_provider_set_internal(
            &state,
            PrepareCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
            },
            now,
        )
        .expect("prepare manual whole-Provider protocol");
        assert!(matches!(
            preview.plan,
            crate::codex_multirouter::provider_set::CodexProviderSetPlan::Single {
                transport: TransportKind::OpenAiResponses
            }
        ));

        let error = commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider: provider.clone(),
                receipt_ids: receipt_ids.clone(),
                digest: preview.digest.clone(),
                intent: CodexProviderSetCommitIntent::AcceptAuto,
            },
            now,
            |_| panic!("wrong manual intent must not publish"),
        )
        .expect_err("manual mode requires explicit manual confirmation");
        assert!(
            error.contains("codex_provider_set_manual_intent_required"),
            "unexpected commit error: {error}"
        );
        assert!(db
            .get_all_providers("codex")
            .expect("read Providers")
            .is_empty());
        assert!(db
            .list_protocol_probe_observations("provider-a")
            .expect("read observations after rejected manual intent")
            .is_empty());

        commit_codex_provider_set_internal_with_publisher(
            &state,
            CommitCodexProviderSetRequest {
                provider,
                receipt_ids,
                digest: preview.digest,
                intent: CodexProviderSetCommitIntent::ConfirmManual,
            },
            now,
            |_| panic!("a Single manual Provider has no Router projection"),
        )
        .expect("commit manual whole-Provider protocol");
        assert!(db
            .get_provider_by_id("provider-a", "codex")
            .expect("read Provider")
            .is_some());
        assert_eq!(
            db.list_protocol_probe_observations("provider-a")
                .expect("read observations after manual override")
                .len(),
            4
        );
    }

    #[test]
    fn batch_finished_counts_verified_partial_and_failed_models() {
        let records = vec![
            probe_record(
                "model-a",
                Some(TransportKind::OpenAiResponses),
                ProbeReadiness::Verified,
            ),
            probe_record(
                "model-b",
                Some(TransportKind::OpenAiChat),
                ProbeReadiness::Partial,
            ),
        ];

        assert_eq!(
            batch_finished_event(3, &records),
            ProtocolProbeProgressEvent::BatchFinished {
                total: 3,
                verified: 1,
                partial: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn explicit_preflight_compiles_multirouter_routes_instead_of_the_local_router_endpoint() {
        let target = ordinary_provider();
        let router = router_provider(&target.id);
        let providers = HashMap::from([(target.id.clone(), target)]);

        let (candidates, is_router) = compile_preflight_candidates(
            &router,
            &providers,
            CodexProtocolProbeScope::AllEnabledModels,
        )
        .expect("compile routed preflight");

        assert!(is_router);
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|candidate| {
            candidate.provider_id.as_deref() == Some("router-provider")
                && candidate.route_id.as_deref() == Some("target-route")
                && candidate.canonical_endpoint() == "https://example.test/v1"
        }));
    }

    #[test]
    fn automatic_preflight_compiles_only_models_that_follow_automatic_protocol_selection() {
        let mut provider = ordinary_provider();
        let meta = provider.meta.get_or_insert_with(ProviderMeta::default);
        meta.codex_protocol_mode = Some(CodexProtocolMode::Manual);
        meta.codex_protocol_overrides
            .insert("model-a".to_string(), CodexProtocolOverride::OpenaiChat);
        let original = provider.clone();

        let (candidates, is_router) = compile_preflight_candidates(
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AutomaticModels,
        )
        .expect("compile ordinary Provider preflight");

        assert!(!is_router);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.public_model.as_str())
                .collect::<Vec<_>>(),
            vec!["model-b"]
        );
        assert_eq!(
            serde_json::to_value(provider).expect("serialize Provider after compile"),
            serde_json::to_value(original).expect("serialize original Provider"),
            "preflight candidate compilation must not mutate the Provider draft"
        );
    }

    #[test]
    fn explicit_preflight_compiles_every_enabled_model_despite_manual_overrides() {
        let mut provider = ordinary_provider();
        let meta = provider.meta.get_or_insert_with(ProviderMeta::default);
        meta.codex_protocol_mode = Some(CodexProtocolMode::Manual);
        meta.codex_protocol_overrides
            .insert("model-a".to_string(), CodexProtocolOverride::OpenaiChat);

        let (candidates, is_router) = compile_preflight_candidates(
            &provider,
            &HashMap::new(),
            CodexProtocolProbeScope::AllEnabledModels,
        )
        .expect("compile explicit Provider validation");

        assert!(!is_router);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.public_model.as_str())
                .collect::<Vec<_>>(),
            vec!["model-a", "model-b"]
        );
    }

    #[tokio::test]
    async fn concurrent_provider_preflight_waits_for_same_physical_target() {
        let state = AppState::new(Arc::new(crate::database::Database::memory().unwrap()));
        let candidate = alias_candidate("provider-b", "route-b", "alias-b");
        let lease = state
            .try_acquire_protocol_probe(&candidate.lease_key())
            .unwrap();
        let reporter = |_| {};
        let pending = super::run_candidate_result_with_reporter(&state, candidate, &reporter);
        tokio::pin!(pending);
        assert!(
            futures::poll!(&mut pending).is_pending(),
            "a concurrent Provider must wait, not fail with probe_in_progress"
        );
        drop(lease);
        // Do not poll again: this test verifies admission without sending a paid request.
    }

    #[tokio::test]
    async fn concurrent_batch_bounds_work_refills_slots_and_preserves_alias_order() {
        let mut candidates = Vec::new();
        let mut releases = HashMap::new();
        let mut senders = Vec::new();
        for index in 0..5 {
            let mut candidate = alias_candidate("provider", "route", &format!("model-{index}"));
            candidate.upstream_model = format!("upstream-{index}");
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            releases.insert(candidate.upstream_model.clone(), rx);
            senders.push(Some(tx));
            candidates.push(candidate);
        }
        let mut alias = candidates[0].clone();
        alias.public_model = "alias-0".into();
        candidates.insert(1, alias);
        let started = Arc::new(AtomicUsize::new(0));
        let count = started.clone();
        let batch = run_candidate_batch_with_observations(candidates, move |candidate| {
            let release = releases
                .remove(&candidate.upstream_model)
                .expect("deduplicated");
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                release.await.unwrap();
                Ok(ProtocolCompatibilityProbeResult {
                    selected_transport: Some(TransportKind::OpenAiChat),
                    readiness: ProbeReadiness::Partial,
                    branches: Vec::new(),
                })
            }
        });
        tokio::pin!(batch);
        assert!(futures::poll!(&mut batch).is_pending());
        assert_eq!(
            started.load(Ordering::SeqCst),
            3,
            "three models must overlap, aliases must not occupy a slot"
        );
        senders[1].take().unwrap().send(()).unwrap();
        assert!(futures::poll!(&mut batch).is_pending());
        assert_eq!(
            started.load(Ordering::SeqCst),
            4,
            "a fast model frees a slot even while the first is pending"
        );
        for sender in senders.into_iter().flatten() {
            sender.send(()).unwrap();
        }
        let result = batch.await.unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 5);
        assert_eq!(
            result
                .records
                .iter()
                .map(|r| r.target.public_model.as_str())
                .collect::<Vec<_>>(),
            vec!["model-0", "alias-0", "model-1", "model-2", "model-3", "model-4"]
        );
        assert_eq!(result.observations.len(), 12);
        for (record, observations) in result
            .records
            .iter()
            .zip(result.observations.chunks_exact(2))
        {
            assert!(observations
                .iter()
                .all(|o| o.target.public_model == record.target.public_model));
        }
    }

    #[tokio::test]
    async fn routed_aliases_share_one_physical_probe_but_persist_distinct_profiles() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_probe = calls.clone();
        let candidates = vec![
            alias_candidate("router", "qwen", "qwen3.8"),
            alias_candidate("router", "qwen", "qwen-flash"),
        ];

        let records = run_candidate_batch_with(candidates, move |_| {
            calls_for_probe.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(ProtocolCompatibilityProbeResult {
                selected_transport: Some(TransportKind::OpenAiChat),
                readiness: ProbeReadiness::Partial,
                branches: Vec::new(),
            }))
        })
        .await
        .expect("run batch");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].target.public_model, "qwen3.8");
        assert_eq!(records[1].target.public_model, "qwen-flash");
        assert_ne!(records[0].storage_key(), records[1].storage_key());
    }

    #[tokio::test]
    async fn batch_keeps_one_selection_receipt_and_two_transport_observations() {
        let candidate = alias_candidate("provider-a", "route-a", "qwen3.8");
        let batch = run_candidate_batch_with_observations(vec![candidate], |_| {
            std::future::ready(Ok(ProtocolCompatibilityProbeResult {
                selected_transport: Some(TransportKind::OpenAiResponses),
                readiness: ProbeReadiness::Verified,
                branches: Vec::new(),
            }))
        })
        .await
        .expect("run batch");

        assert_eq!(batch.records.len(), 1);
        assert_eq!(batch.observations.len(), 2);
        assert_eq!(
            batch.records[0].result.selected_transport,
            Some(TransportKind::OpenAiResponses)
        );
        assert!(batch
            .observations
            .iter()
            .any(|record| record.target.transport == TransportKind::OpenAiResponses));
        assert!(batch
            .observations
            .iter()
            .any(|record| record.target.transport == TransportKind::OpenAiChat));
    }

    #[test]
    fn responses_recommendation_materializes_one_verified_observation_per_transport() {
        let candidate = alias_candidate("provider-a", "route-a", "qwen3.8");
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_responses",
            "readiness": "verified",
            "branches": [
                {
                    "assessment": {
                        "transport": "open_ai_responses",
                        "baseline": "passed",
                        "streaming": "passed",
                        "forced_tool": "passed",
                        "continuation": "passed"
                    },
                    "reasoning_shape": {
                        "semantic": "summary",
                        "source": "native_responses",
                        "pre_tool_visible_content": "absent"
                    },
                    "evidence": []
                },
                {
                    "assessment": {
                        "transport": "open_ai_chat",
                        "baseline": "passed",
                        "streaming": "passed",
                        "forced_tool": "passed",
                        "continuation": "passed"
                    },
                    "reasoning_shape": {
                        "semantic": "readable",
                        "source": "reasoning_content",
                        "pre_tool_visible_content": "absent"
                    },
                    "evidence": []
                }
            ]
        }))
        .expect("deserialize probe result");

        let observations = build_observation_records_for_result(&candidate, &result, 100)
            .expect("materialize observations");

        assert_eq!(observations.len(), 2);
        for transport in [TransportKind::OpenAiResponses, TransportKind::OpenAiChat] {
            let observation = observations
                .iter()
                .find(|record| record.target.transport == transport)
                .expect("transport observation");
            assert_eq!(observation.target, candidate.target_key(transport).unwrap());
            assert_eq!(
                observation.result.selected_transport,
                result.selected_transport
            );
            assert_eq!(observation.result.readiness, ProbeReadiness::Verified);
            assert_eq!(observation.result.branches.len(), 1);
            assert_eq!(
                observation.result.branches[0].assessment.transport,
                transport
            );
        }
    }

    #[test]
    fn partial_chat_branch_is_saved_without_downgrading_responses_observation() {
        let candidate = alias_candidate("provider-a", "route-a", "qwen3.8");
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_responses",
            "readiness": "verified",
            "branches": [
                {
                    "assessment": {
                        "transport": "open_ai_responses",
                        "baseline": "passed",
                        "streaming": "passed",
                        "forced_tool": "passed",
                        "continuation": "passed"
                    },
                    "reasoning_shape": {
                        "semantic": "summary",
                        "source": "native_responses",
                        "pre_tool_visible_content": "absent"
                    },
                    "evidence": []
                },
                {
                    "assessment": {
                        "transport": "open_ai_chat",
                        "baseline": "passed",
                        "streaming": "failed",
                        "forced_tool": "passed",
                        "continuation": "unsupported"
                    },
                    "reasoning_shape": {
                        "semantic": "readable",
                        "source": "reasoning_content",
                        "pre_tool_visible_content": "absent"
                    },
                    "evidence": []
                }
            ]
        }))
        .expect("deserialize probe result");

        let observations = build_observation_records_for_result(&candidate, &result, 100)
            .expect("materialize observations");
        let responses = observations
            .iter()
            .find(|record| record.target.transport == TransportKind::OpenAiResponses)
            .unwrap();
        let chat = observations
            .iter()
            .find(|record| record.target.transport == TransportKind::OpenAiChat)
            .unwrap();

        assert_eq!(responses.result.readiness, ProbeReadiness::Verified);
        assert_eq!(chat.result.readiness, ProbeReadiness::Partial);
        assert!(responses.expires_at > chat.expires_at);
        assert_eq!(
            responses.result.selected_transport,
            chat.result.selected_transport
        );
    }

    #[test]
    fn automatic_probe_cache_reuses_only_unexpired_current_version_evidence() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db.clone());
        let candidate = alias_candidate("router", "qwen", "qwen3.8");
        let result = ProtocolCompatibilityProbeResult {
            selected_transport: Some(TransportKind::OpenAiChat),
            readiness: ProbeReadiness::Verified,
            branches: Vec::new(),
        };
        let mut current = super::build_record_for_result(
            &candidate,
            result.clone(),
            chrono::Utc::now().timestamp(),
        )
        .expect("build current record");
        current.tested_at = 100;
        current.expires_at = 200;
        db.save_protocol_compatibility_result(&current)
            .expect("save current record");

        assert_eq!(
            find_cached_candidate_result(&state, &candidate, 150).expect("read cache"),
            Some(result.clone())
        );
        assert_eq!(
            find_cached_candidate_result(&state, &candidate, 201).expect("expired cache"),
            None
        );

        let mut stale_version =
            ProtocolCompatibilityRecord::new(current.target.clone(), result, 300, 400);
        stale_version.probe_version = 0;
        db.save_protocol_compatibility_result(&stale_version)
            .expect("replace with stale version");
        assert_eq!(
            find_cached_candidate_result(&state, &candidate, 350).expect("versioned cache"),
            None
        );
    }

    #[tokio::test]
    async fn explicit_preflight_receipt_is_consumed_by_save_after_provider_id_changes() {
        let state = AppState::new(Arc::new(Database::memory().expect("memory database")));
        let draft = alias_candidate("codex-draft", "draft", "qwen3.8");
        let persisted = alias_candidate("real-provider", "saved-route", "qwen3.8");
        assert_eq!(draft.lease_key(), persisted.lease_key());

        let expected = ProtocolCompatibilityProbeResult {
            selected_transport: Some(TransportKind::OpenAiResponses),
            readiness: ProbeReadiness::Verified,
            branches: Vec::new(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let explicit_calls = calls.clone();
        let explicit_result = expected.clone();
        let observed = run_explicit_candidate_result_with(&state, draft, move |_| {
            explicit_calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(explicit_result.clone()))
        })
        .await
        .expect("explicit preflight");
        assert_eq!(observed, expected);

        let automatic_calls = calls.clone();
        let fallback_result = ProtocolCompatibilityProbeResult {
            selected_transport: Some(TransportKind::OpenAiChat),
            readiness: ProbeReadiness::Partial,
            branches: Vec::new(),
        };
        let reused = run_automatic_candidate_result_with(&state, persisted.clone(), move |_| {
            automatic_calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(fallback_result.clone()))
        })
        .await
        .expect("save reuses explicit preflight");
        assert_eq!(reused, expected);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second_save_calls = calls.clone();
        let second_save_result = ProtocolCompatibilityProbeResult {
            selected_transport: Some(TransportKind::OpenAiChat),
            readiness: ProbeReadiness::Partial,
            branches: Vec::new(),
        };
        let after_consumption = run_automatic_candidate_result_with(&state, persisted, move |_| {
            second_save_calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(second_save_result.clone()))
        })
        .await
        .expect("one-shot receipt is consumed");
        assert_eq!(
            after_consumption.selected_transport,
            Some(TransportKind::OpenAiChat)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn manual_override_plan_apply_and_clear_are_revision_guarded() {
        let db = Arc::new(Database::memory().expect("memory database"));
        let state = AppState::new(db);
        let target = ProbeTargetKey::new(
            "provider-a",
            Some("route-a"),
            "public-model",
            "upstream-model",
            TransportKind::OpenAiChat,
            "https://example.test/v1/chat/completions",
            "bearer",
        )
        .unwrap()
        .with_credential("secret-a");

        let invalid = plan_reasoning_override(
            &state,
            PlanReasoningOverrideRequest {
                target: target.clone(),
                override_spec: ManualReasoningOverride::new(
                    ReasoningSemantic::Summary,
                    ReasoningSource::NativeResponses,
                    HistoryReplay::Omit,
                ),
                projection: ReasoningProjection::RawReasoningText,
                reason: "invalid raw projection".to_string(),
                expected_revision: 0,
            },
        )
        .expect_err("summary evidence cannot become raw reasoning");
        assert!(invalid.contains("validation_failed"));

        let plan = plan_reasoning_override(
            &state,
            PlanReasoningOverrideRequest {
                target: target.clone(),
                override_spec: ManualReasoningOverride::new(
                    ReasoningSemantic::Readable,
                    ReasoningSource::ReasoningContent,
                    HistoryReplay::ChatReasoningContent,
                ),
                projection: ReasoningProjection::RawReasoningText,
                reason: "provider documentation confirms reasoning_content".to_string(),
                expected_revision: 0,
            },
        )
        .expect("plan override");
        assert!(!plan
            .plan_token
            .contains("provider documentation confirms reasoning_content"));

        let conflict = apply_reasoning_override(
            &state,
            ApplyReasoningOverrideRequest {
                plan_token: plan.plan_token.clone(),
                expected_revision: 1,
            },
        )
        .expect_err("apply must use planned revision");
        assert!(conflict.contains("revision_conflict"));

        let applied = apply_reasoning_override(
            &state,
            ApplyReasoningOverrideRequest {
                plan_token: plan.plan_token,
                expected_revision: 0,
            },
        )
        .expect("apply override");
        assert_eq!(applied.manual_override.as_ref().unwrap().revision, 1);
        assert_eq!(
            applied.effective_projection,
            ReasoningProjection::RawReasoningText
        );
        assert_eq!(
            inspect_reasoning_compatibility(&state, target.clone())
                .expect("inspect override")
                .effective_projection,
            ReasoningProjection::RawReasoningText
        );

        let cleared = clear_reasoning_override(
            &state,
            ClearReasoningOverrideRequest {
                target,
                expected_revision: 1,
            },
        )
        .expect("clear override");
        assert!(cleared.manual_override.is_none());
        assert_eq!(cleared.revision, 2);
    }
}
