use crate::codex_multirouter::catalog::{
    catalog_models, has_api_key_group_alias_marker, is_generated_api_key_group_model,
    lookup_catalog_model, CatalogModelIndex, CatalogModelLookup,
};
use crate::codex_multirouter::schema::{
    validate_v2, CodexModelSelection, CodexRouteAuthPolicy, CodexRoutingConfigV2,
    CodexRoutingRouteV2,
};
use crate::proxy::json_canonical::{canonical_json_string, short_sha256_hex};
use crate::proxy::providers::codex_reasoning::{
    resolve_subagent_reasoning_capability, CodexModelReasoningCapability, CodexReasoningEffort,
};
use crate::Provider;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledCodexRoutingPlan {
    pub routes: Vec<CompiledCodexRoute>,
    pub visible_models: Vec<String>,
    pub model_catalog: Vec<CompiledCodexModel>,
    pub spawn_agent_models: Vec<String>,
    pub dependency_fingerprint: String,
    pub warnings: Vec<CompilerWarning>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledCodexRoute {
    pub id: String,
    pub label: Option<String>,
    pub enabled: bool,
    pub target_provider_id: String,
    pub match_prefixes: Vec<String>,
    pub auth_policy: CodexRouteAuthPolicy,
    pub visible_models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledCodexModel {
    pub visible_model: String,
    pub canonical_model: String,
    pub upstream_model: String,
    pub display_name: String,
    pub target_provider_id: String,
    pub target_provider_name: String,
    pub route_id: String,
    pub api_format: String,
    pub api_format_source: String,
    #[serde(skip)]
    pub(crate) source_index: usize,
    #[serde(skip)]
    pub sort_index: Option<usize>,
    pub capability_summary: CodexModelCapabilitySummary,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexModelCapabilitySummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
    /// Sanitized copy of a malformed provider declaration for diagnostics only.
    /// This field is never projected into the routable model catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_reasoning_diagnostic: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_cache: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_ultra: Option<Value>,
    /// Codex Desktop needs this transport-level declaration to decide whether
    /// a reasoning item is a raw reasoning stream rather than a summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_summary_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_summary: Option<String>,
    pub context_window_source: String,
    pub input_modalities_source: String,
    pub reasoning_source: String,
    pub codex_cache_source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompilerWarning {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRoutingCompileError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for CodexRoutingCompileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CodexRoutingCompileError {}

/// Compile a schema-v2 Router directly from the current Provider collection.
/// Every non-runtime consumer must use this entry point instead of reading the
/// Router's derived `modelCatalog` snapshot.
pub fn compile_provider_v2(
    router_provider: &Provider,
    providers: &HashMap<String, Provider>,
) -> Result<Option<(CodexRoutingConfigV2, CompiledCodexRoutingPlan)>, CodexRoutingCompileError> {
    let Some(plan) = enabled_provider_v2_plan(router_provider)? else {
        return Ok(None);
    };
    let compiled = compile_v2(&plan, providers)?;
    Ok(Some((plan, compiled)))
}

pub(crate) fn enabled_provider_v2_plan(
    router_provider: &Provider,
) -> Result<Option<CodexRoutingConfigV2>, CodexRoutingCompileError> {
    let Some(routing) = router_provider.settings_config.get("codexRouting") else {
        return Ok(None);
    };
    let document = crate::codex_multirouter::schema::CodexRoutingDocument::parse(routing).map_err(
        |error| CodexRoutingCompileError {
            code: error.code,
            message: error.message,
        },
    )?;
    let crate::codex_multirouter::schema::CodexRoutingDocument::V2(plan) = document else {
        return Ok(None);
    };
    Ok(plan.enabled.then_some(plan))
}

#[derive(Clone)]
struct ModelCandidate<'a> {
    route_index: usize,
    route_id: &'a str,
    provider: &'a Provider,
    visible_model: String,
    canonical_model: String,
    upstream_model: String,
    model_entry: &'a Value,
    explicit_aliases: Vec<String>,
}

type GroupAliasOwners = HashMap<String, Option<(usize, *const Value)>>;

#[cfg(test)]
thread_local! {
    static ROUTER_COMPILATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROUTE_AUTH_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MODEL_CAPABILITY_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn router_compilation_count() -> usize {
    ROUTER_COMPILATIONS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn route_auth_resolution_count() -> usize {
    ROUTE_AUTH_RESOLUTIONS.with(std::cell::Cell::get)
}

pub fn compile_v2(
    plan: &CodexRoutingConfigV2,
    providers: &HashMap<String, Provider>,
) -> Result<CompiledCodexRoutingPlan, CodexRoutingCompileError> {
    #[cfg(test)]
    ROUTER_COMPILATIONS.with(|count| count.set(count.get() + 1));

    let providers = providers
        .iter()
        .map(|(id, provider)| {
            let mut provider = provider.clone();
            crate::codex_multirouter::catalog::normalize_settings(&mut provider.settings_config);
            (id.clone(), provider)
        })
        .collect::<HashMap<_, _>>();
    if let Err(issues) = validate_v2(plan, &providers) {
        let issue = issues
            .first()
            .expect("validation returned an empty issue list");
        return Err(CodexRoutingCompileError {
            code: issue.code.clone(),
            message: issue.message.clone(),
        });
    }

    let mut catalogs = HashMap::new();
    for route in plan.routes.iter().filter(|route| route.enabled) {
        if let Some(provider) = providers.get(&route.target_provider_id) {
            catalogs
                .entry(route.target_provider_id.as_str())
                .or_insert_with(|| CatalogModelIndex::new(&provider.settings_config));
        }
    }
    let mut warnings = Vec::new();
    let mut group_alias_owners = HashMap::new();
    let candidates = collect_candidates(
        plan,
        &providers,
        &catalogs,
        &mut group_alias_owners,
        &mut warnings,
    )?;
    let collision_counts = canonical_collision_counts(&candidates);
    let canonical_owners = canonical_owner_counts(&candidates);
    let mut used_visible: HashSet<_> = group_alias_owners.keys().cloned().collect();
    let mut model_catalog = Vec::new();
    let official_models = crate::codex_config::codex_official_models_snapshot().unwrap_or_default();
    let library = crate::reasoning_capabilities::catalog::global_library();
    let mut route_visible_models = vec![Vec::new(); plan.routes.len()];

    // Candidates are collected in route order. Keep just the active route's
    // authentication context and reuse it for all its catalog rows.
    for route_candidates in candidates.chunk_by(|left, right| left.route_index == right.route_index)
    {
        let first = &route_candidates[0];
        let route = &plan.routes[first.route_index];
        let catalog = &catalogs[route.target_provider_id.as_str()];
        let platform =
            crate::reasoning_capabilities::provider_metadata::detect_platform(first.provider);
        #[cfg(test)]
        ROUTE_AUTH_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        let materialized = crate::proxy::providers::materialize_codex_v2_auth_context(
            first.provider,
            &route.auth_policy,
        );
        let auth_changed =
            !crate::codex_context::official_auth_binding_matches(&materialized, first.provider);
        let context = if auth_changed {
            &materialized
        } else {
            first.provider
        };
        let is_official = crate::codex_config::codex_provider_record_is_official(context);
        let trusted_models = std::cell::OnceCell::new();
        let official_context_models = || {
            trusted_models
                .get_or_init(|| {
                    crate::codex_context::trusted_official_models_from(context, || &official_models)
                })
                .as_slice()
        };

        for candidate in route_candidates {
            if auth_changed && is_official {
                // Validate the selected row using the actual route auth owner.
                crate::codex_context::validate_official_context_rows(
                    context,
                    None,
                    std::slice::from_ref(candidate.model_entry),
                    official_context_models(),
                )
                .map_err(|error| CodexRoutingCompileError {
                    code: "route_auth_context_unverified".into(),
                    message: format!("Route '{}' context: {error}", route.id),
                })?;
            }

            let automatic;
            let visible_names = if candidate.explicit_aliases.is_empty() {
                let canonical_key = candidate.canonical_model.to_ascii_lowercase();
                automatic = automatic_visible_model(
                    candidate,
                    collision_counts.get(&canonical_key).copied().unwrap_or(1),
                    canonical_owners.get(&canonical_key).copied().unwrap_or(0),
                );
                std::slice::from_ref(&automatic)
            } else {
                candidate.explicit_aliases.as_slice()
            };

            let (api_format, api_format_source) =
                effective_api_format(candidate.provider, candidate.model_entry);
            let context_window =
                effective_context_window(context, candidate.model_entry, |model, maximum| {
                    if is_official {
                        crate::codex_context::resolved_from_models(
                            model,
                            maximum,
                            official_context_models(),
                        )
                    } else {
                        None
                    }
                });
            let capability_summary = effective_capability_summary(
                candidate.provider,
                candidate.model_entry,
                effective_reasoning_capability(
                    candidate.provider,
                    candidate.model_entry,
                    catalog,
                    platform,
                    library.as_deref(),
                    &official_models,
                ),
                &api_format,
                platform,
                context_window,
            );

            let compiled = CompiledCodexModel {
                visible_model: String::new(),
                canonical_model: candidate.canonical_model.clone(),
                upstream_model: candidate.upstream_model.clone(),
                display_name: model_display_name(candidate.model_entry, &candidate.canonical_model),
                target_provider_id: candidate.provider.id.clone(),
                target_provider_name: candidate.provider.name.clone(),
                route_id: candidate.route_id.to_string(),
                api_format,
                api_format_source,
                source_index: 0,
                sort_index: None,
                capability_summary,
            };
            let mut project_alias = |requested_visible: &str, mut model: CompiledCodexModel| {
                let visible_key = requested_visible.trim().to_ascii_lowercase();
                if group_alias_owners.get(&visible_key).is_some_and(|owner| {
                    *owner
                        == Some((
                            candidate.route_index,
                            std::ptr::from_ref(candidate.model_entry),
                        ))
                }) {
                    group_alias_owners.remove(&visible_key);
                    used_visible.remove(&visible_key);
                }
                model.visible_model = unique_visible_model(
                    requested_visible,
                    candidate.provider,
                    candidate.route_id,
                    &mut used_visible,
                    &mut warnings,
                );
                model.source_index = model_catalog.len();
                route_visible_models[candidate.route_index].push(model.visible_model.clone());
                model_catalog.push(model);
            };
            let (last, preceding) = visible_names
                .split_last()
                .expect("candidate has a visible model");
            for requested_visible in preceding {
                project_alias(requested_visible, compiled.clone());
            }
            project_alias(last, compiled);
        }
    }
    drop(candidates);

    apply_router_model_order(plan, &mut model_catalog);
    // Route membership is unchanged by presentation ordering. Keep its derived
    // model list in the same order as the canonical compiled catalog so API
    // consumers do not see a second, pre-ordering representation.
    let model_ranks = model_catalog
        .iter()
        .enumerate()
        .map(|(rank, model)| (model.visible_model.as_str(), rank))
        .collect::<HashMap<_, _>>();
    for route_models in &mut route_visible_models {
        route_models.sort_by_key(|model| {
            model_ranks
                .get(model.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }
    // The main-model preference is projected separately through
    // supported_router_default_effort. Keep Provider-native capabilities intact:
    // Sub-Agent model_default must not inherit a main-model picker override.

    let routes = plan
        .routes
        .iter()
        .enumerate()
        .map(|(index, route)| CompiledCodexRoute {
            id: route.id.clone(),
            label: route.label.clone().or_else(|| {
                providers
                    .get(&route.target_provider_id)
                    .map(|provider| provider.name.trim().to_string())
                    .filter(|name| !name.is_empty())
            }),
            enabled: route.enabled,
            target_provider_id: route.target_provider_id.clone(),
            match_prefixes: route.match_prefixes.clone(),
            auth_policy: route.auth_policy.clone(),
            visible_models: route_visible_models[index].clone(),
        })
        .collect::<Vec<_>>();
    let visible_models = model_catalog
        .iter()
        .map(|model| model.visible_model.clone())
        .collect::<Vec<_>>();
    let visible_model_set = visible_models.iter().collect::<HashSet<_>>();
    let mut spawn_agent_models = plan
        .spawn_agent_models
        .iter()
        .filter(|model| visible_model_set.contains(model))
        .cloned()
        .collect::<Vec<_>>();
    // spawnAgentModels 只表达用户的优先顺序，不是另一份模型白名单。Provider
    // 新增模型后，在保留有效显式顺序的前提下按当前可路由目录补满 Codex 的前五窗口。
    for model in &visible_models {
        if spawn_agent_models.len() >= 5 {
            break;
        }
        if !spawn_agent_models.contains(model) {
            spawn_agent_models.push(model.clone());
        }
    }
    let dependency_fingerprint = dependency_fingerprint(plan, &providers, &model_catalog)?;

    Ok(CompiledCodexRoutingPlan {
        routes,
        visible_models,
        model_catalog,
        spawn_agent_models,
        dependency_fingerprint,
        warnings,
    })
}

fn collect_candidates<'a>(
    plan: &'a CodexRoutingConfigV2,
    providers: &'a HashMap<String, Provider>,
    catalogs: &HashMap<&str, CatalogModelIndex<'a>>,
    group_alias_owners: &mut GroupAliasOwners,
    warnings: &mut Vec<CompilerWarning>,
) -> Result<Vec<ModelCandidate<'a>>, CodexRoutingCompileError> {
    let mut candidates = Vec::new();
    for (route_index, route) in plan.routes.iter().enumerate() {
        if !route.enabled {
            continue;
        }
        let provider =
            providers
                .get(&route.target_provider_id)
                .ok_or_else(|| CodexRoutingCompileError {
                    code: "target_provider_missing".to_string(),
                    message: format!(
                        "route {} targets provider `{}` which does not exist",
                        route_display(route, None),
                        route.target_provider_id,
                    ),
                })?;
        let entries = provider_model_entries(provider)?;
        let catalog = &catalogs[route.target_provider_id.as_str()];
        let ambiguous_model_error = |model: &str| CodexRoutingCompileError {
            code: "catalog_model_ambiguous".to_string(),
            message: format!(
                "route {} selects ambiguous catalog model `{model}` from provider {}",
                route_display(route, Some(provider)),
                provider_display(provider),
            ),
        };
        let selected = match &route.model_selection {
            CodexModelSelection::All => None,
            CodexModelSelection::Include { models } => {
                let mut canonical_models = HashSet::new();
                let mut references = HashMap::new();
                for reference in models {
                    // Resolve against the complete inventory first. An exact
                    // public owner, including an excluded one, must not be
                    // reinterpreted as a sibling's upstream identity.
                    let canonical = match catalog.lookup(reference) {
                        CatalogModelLookup::Found(row) => {
                            model_name(row).map(|model| model.to_ascii_lowercase())
                        }
                        CatalogModelLookup::Missing => None,
                        CatalogModelLookup::Ambiguous => {
                            return Err(ambiguous_model_error(reference));
                        }
                    };
                    if let Some(model) = canonical.as_ref() {
                        canonical_models.insert(model.clone());
                    }
                    references.insert(reference.trim().to_ascii_lowercase(), canonical);
                }
                Some((canonical_models, references))
            }
        };
        let mut found = HashSet::new();
        let mut seen_canonical = HashSet::new();
        let route_candidate_start = candidates.len();
        for model_entry in entries {
            let Some(visible_model) = model_name(model_entry) else {
                continue;
            };
            let canonical_model = visible_model.clone();
            let upstream_model = upstream_model(model_entry, &canonical_model);
            let canonical_key = canonical_model.to_ascii_lowercase();
            if selected
                .as_ref()
                .is_some_and(|(models, _)| !models.contains(&canonical_key))
            {
                continue;
            }
            // Every reader must agree on the public model's owner. Choosing
            // the first duplicate here while runtime lookup rejects it as
            // ambiguous would project a different wire/capability contract.
            // An excluded duplicate still owns its exact public identity, so
            // fail closed instead of silently routing around that exclusion.
            if matches!(
                catalog.lookup(&canonical_model),
                CatalogModelLookup::Ambiguous
            ) {
                return Err(ambiguous_model_error(&canonical_model));
            }
            if !seen_canonical.insert(canonical_key.clone()) {
                continue;
            }
            found.insert(canonical_key);
            candidates.push(ModelCandidate {
                route_index,
                route_id: &route.id,
                provider,
                visible_model,
                canonical_model,
                upstream_model,
                model_entry,
                explicit_aliases: Vec::new(),
            });
        }
        if let Some((_, selected)) = selected {
            let mut missing = selected
                .into_iter()
                .filter(|(_, canonical)| {
                    canonical
                        .as_ref()
                        .is_none_or(|model| !found.contains(model))
                })
                .map(|(reference, _)| reference)
                .collect::<Vec<_>>();
            missing.sort();
            for missing in missing {
                warnings.push(CompilerWarning {
                    code: "selected_model_unavailable".to_string(),
                    route_id: Some(route.id.clone()),
                    message: format!(
                        "route {} keeps unavailable selected model `{missing}` from provider {}; it is excluded from the current projection",
                        route_display(route, Some(provider)),
                        provider_display(provider),
                    ),
                });
            }
        }
        let selected_candidates = &mut candidates[route_candidate_start..];
        if route.aliases.is_empty() {
            continue;
        }
        let mut selected_rows = HashMap::new();
        let mut selected_upstreams = HashMap::new();
        for (index, candidate) in selected_candidates.iter().enumerate() {
            selected_rows.insert(std::ptr::from_ref(candidate.model_entry), index);
            selected_upstreams
                .entry(candidate.upstream_model.to_ascii_lowercase())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(index));
        }
        for (alias, target) in &route.aliases {
            let alias = alias.trim();
            if alias.is_empty() {
                continue;
            }
            let group_target = explicit_group_alias_target(catalog, alias, target);
            let owner = group_target
                .map(|target| match target {
                    CatalogModelLookup::Found(row) => {
                        Ok(selected_rows.get(&std::ptr::from_ref(row)).copied())
                    }
                    CatalogModelLookup::Ambiguous => Err(()),
                    CatalogModelLookup::Missing => Ok(None),
                })
                .unwrap_or_else(|| {
                    resolve_route_alias_owner(
                        catalog,
                        &selected_rows,
                        &selected_upstreams,
                        alias,
                        target,
                    )
                })
                .map_err(|()| CodexRoutingCompileError {
                    code: "alias_target_ambiguous".to_string(),
                    message: format!(
                    "route {} alias `{alias}` targets ambiguous model `{target}` from provider {}",
                    route_display(route, Some(provider)),
                    provider_display(provider),
                ),
                })?;
            if group_target.is_some() {
                group_alias_owners
                    .entry(alias.to_ascii_lowercase())
                    .or_insert_with(|| {
                        owner.map(|index| {
                            (
                                route_index,
                                std::ptr::from_ref(selected_candidates[index].model_entry),
                            )
                        })
                    });
            }
            if let Some(owner) = owner {
                selected_candidates[owner]
                    .explicit_aliases
                    .push(alias.to_string());
            } else {
                warnings.push(CompilerWarning {
                    code: "alias_target_unavailable".to_string(),
                    route_id: Some(route.id.clone()),
                    message: format!(
                        "route {} alias `{alias}` targets model `{target}` which is not selected from provider {}",
                        route_display(route, Some(provider)),
                        provider_display(provider),
                    ),
                });
            }
        }
    }
    Ok(candidates)
}

/// A saved explicit credential alias reserves its name for the declared group.
/// A catalog update can introduce a different public row using that name.
fn explicit_group_alias_target<'a>(
    catalog: &CatalogModelIndex<'a>,
    visible: &str,
    target: &str,
) -> Option<CatalogModelLookup<'a>> {
    let target = target.trim();
    if visible.eq_ignore_ascii_case(target) || !catalog.has_public_model(visible) {
        return None;
    }
    if catalog.has_public_model(target) {
        return match catalog.lookup(target) {
            lookup @ CatalogModelLookup::Found(row) if is_generated_api_key_group_model(row) => {
                Some(lookup)
            }
            lookup @ CatalogModelLookup::Ambiguous if has_api_key_group_alias_marker(target) => {
                Some(lookup)
            }
            _ => None,
        };
    }
    has_api_key_group_alias_marker(target).then_some(CatalogModelLookup::Missing)
}

/// An alias names one current source row, never every row sharing its wire ID.
/// Exact public identities remain authoritative even when excluded/unselected;
/// only a genuinely non-public target can use a unique selected upstream match.
fn resolve_route_alias_owner(
    catalog: &CatalogModelIndex<'_>,
    selected_rows: &HashMap<*const Value, usize>,
    selected_upstreams: &HashMap<String, Option<usize>>,
    visible: &str,
    target: &str,
) -> Result<Option<usize>, ()> {
    for public in [visible.trim(), target.trim()] {
        if !catalog.has_public_model(public) {
            continue;
        }
        return match catalog.lookup(public) {
            CatalogModelLookup::Found(row) => {
                Ok(selected_rows.get(&std::ptr::from_ref(row)).copied())
            }
            CatalogModelLookup::Ambiguous => Err(()),
            CatalogModelLookup::Missing => Ok(None),
        };
    }
    match selected_upstreams.get(&target.trim().to_ascii_lowercase()) {
        Some(Some(index)) => Ok(Some(*index)),
        Some(None) => Err(()),
        None => Ok(None),
    }
}

/// Reconcile only Router model references from the current source inventory.
/// The caller owns a transaction containing `providers`; never interpret a
/// missing/malformed source catalog as empty or resurrect an emptied include.
/// Profile inventory is deliberately retained for editing and explicit recovery.
pub(crate) fn reconcile_router_policy_references(
    router: &mut Provider,
    providers: &HashMap<String, Provider>,
) -> Result<(), CodexRoutingCompileError> {
    use crate::codex_multirouter::schema::CodexRoutingDocument;
    let invalid = |code: &str, message: &str| CodexRoutingCompileError {
        code: code.to_string(),
        message: message.to_string(),
    };
    let raw = router.settings_config.get("codexRouting").ok_or_else(|| {
        invalid(
            "subagent_policy_requires_v2_router",
            "Sub-Agent policy requires a schema-v2 Router",
        )
    })?;
    let routes_with_aliases = raw
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|route| route.get("aliases").is_some())
        .filter_map(|route| route.get("id").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    let document = CodexRoutingDocument::parse(raw)
        .map_err(|error| invalid(&error.code, "Codex routing configuration is invalid"))?;
    let CodexRoutingDocument::V2(mut plan) = document else {
        return Err(invalid(
            "subagent_policy_requires_v2_router",
            "Sub-Agent policy requires a schema-v2 Router",
        ));
    };
    for route in &mut plan.routes {
        let provider = providers
            .get(route.target_provider_id.trim())
            .ok_or_else(|| {
                invalid(
                    "target_provider_missing",
                    "Target provider does not exist; routing references were not changed",
                )
            })?;
        provider_model_entries(provider)?;
        let resolve =
            |reference: &str| -> Result<Option<(String, String)>, CodexRoutingCompileError> {
                match lookup_catalog_model(&provider.settings_config, reference) {
                    CatalogModelLookup::Found(row)
                        if row.get("enabled").and_then(Value::as_bool) != Some(false) =>
                    {
                        Ok(model_name(row).map(|name| {
                            let upstream = upstream_model(row, &name);
                            (name, upstream)
                        }))
                    }
                    CatalogModelLookup::Ambiguous => Err(invalid(
                        "catalog_model_ambiguous",
                        "Model reference is ambiguous; routing references were not changed",
                    )),
                    _ => Ok(None),
                }
            };
        let mut selected = HashSet::new();
        if let CodexModelSelection::Include { models } = &mut route.model_selection {
            let old_aliases = route.aliases.clone();
            let mut reconciled = Vec::new();
            for reference in models.iter() {
                let resolved = match resolve(reference)? {
                    Some(value) => Some(value),
                    None => match old_aliases
                        .iter()
                        .find(|(alias, _)| alias.eq_ignore_ascii_case(reference.trim()))
                    {
                        Some((_, target)) => resolve(target)?,
                        None => None,
                    },
                };
                let Some((canonical, upstream)) = resolved else {
                    continue;
                };
                if !selected.insert(canonical.to_ascii_lowercase()) {
                    continue;
                }
                // Existing explicit upstream bindings stay upstream bindings.
                reconciled.push(if reference.trim().eq_ignore_ascii_case(&upstream) {
                    upstream
                } else {
                    canonical
                });
            }
            *models = reconciled;
            if models.is_empty() {
                route.enabled = false;
            }
        }
        let include = matches!(route.model_selection, CodexModelSelection::Include { .. });
        let mut aliases = BTreeMap::new();
        for (alias, target) in &route.aliases {
            let Some((canonical, upstream)) = resolve(target)? else {
                continue;
            };
            if alias.trim().is_empty()
                || (include && !selected.contains(&canonical.to_ascii_lowercase()))
            {
                continue;
            }
            aliases.insert(
                alias.trim().to_string(),
                if target.trim().eq_ignore_ascii_case(&upstream) {
                    upstream
                } else {
                    canonical
                },
            );
        }
        route.aliases = aliases;
    }
    let compiled = compile_v2_strict(&plan, providers)?;
    let resolve_visible = |reference: &str| -> Option<String> {
        let exact = compiled
            .model_catalog
            .iter()
            .filter(|model| model.visible_model.eq_ignore_ascii_case(reference.trim()))
            .collect::<Vec<_>>();
        if exact.len() == 1 {
            return Some(exact[0].visible_model.clone());
        }
        if !exact.is_empty() {
            return None;
        }
        let matches = compiled
            .model_catalog
            .iter()
            .filter(|model| {
                model.canonical_model.eq_ignore_ascii_case(reference.trim())
                    || model.upstream_model.eq_ignore_ascii_case(reference.trim())
            })
            .collect::<Vec<_>>();
        (matches.len() == 1).then(|| matches[0].visible_model.clone())
    };
    let canonicalize = |references: &[String], limit: usize| {
        let mut seen = HashSet::new();
        references
            .iter()
            .filter_map(|reference| resolve_visible(reference))
            .filter(|reference| seen.insert(reference.to_ascii_lowercase()))
            .take(limit)
            .collect::<Vec<_>>()
    };
    if let Some(order) = plan.extensions.get("modelOrder").and_then(Value::as_array) {
        let references = order
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        plan.extensions.insert(
            "modelOrder".to_string(),
            json!(canonicalize(&references, usize::MAX)),
        );
    }
    plan.spawn_agent_models = canonicalize(&plan.spawn_agent_models, 5);
    // Preserve the latest unknown/future routing fields by replacing only the
    // known reference projections, never round-tripping the whole typed schema.
    let routing = router
        .settings_config
        .get_mut("codexRouting")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            invalid(
                "invalid_v2_schema",
                "Codex routing configuration is invalid",
            )
        })?;
    let mut routes = serde_json::to_value(&plan.routes)
        .map_err(|_| invalid("invalid_v2_schema", "Unable to encode routing references"))?;
    if let Some(routes) = routes.as_array_mut() {
        for route in routes {
            if route
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| routes_with_aliases.contains(id))
                && route.get("aliases").is_none()
            {
                route["aliases"] = json!({});
            }
        }
    }
    routing.insert("routes".to_string(), routes);
    if let Some(order) = plan.extensions.get("modelOrder") {
        routing.insert("modelOrder".to_string(), order.clone());
    }
    if routing.contains_key("spawnAgentModels") {
        routing.insert(
            "spawnAgentModels".to_string(),
            json!(plan.spawn_agent_models),
        );
    }
    if let Some(config) = router.settings_config.get("config").and_then(Value::as_str) {
        let mut document = config.parse::<toml_edit::DocumentMut>().map_err(|_| {
            invalid(
                "invalid_codex_config",
                "Codex configuration TOML is invalid",
            )
        })?;
        if let Some(model) = document.get("model").and_then(toml_edit::Item::as_str) {
            if let Some(resolved) =
                resolve_visible(model).or_else(|| compiled.visible_models.first().cloned())
            {
                document["model"] = toml_edit::value(resolved);
            } else {
                document.as_table_mut().remove("model");
            }
            router.settings_config["config"] = json!(document.to_string());
        }
    }
    if let Some(settings) = router.settings_config.as_object_mut() {
        settings.remove("modelCatalog");
        settings.remove("model_catalog");
    }
    Ok(())
}

pub fn compile_v2_strict(
    plan: &CodexRoutingConfigV2,
    providers: &HashMap<String, Provider>,
) -> Result<CompiledCodexRoutingPlan, CodexRoutingCompileError> {
    let compiled = compile_v2(plan, providers)?;
    if let Some(warning) = compiled.warnings.iter().find(|warning| {
        matches!(
            warning.code.as_str(),
            "selected_model_unavailable" | "alias_target_unavailable"
        )
    }) {
        return Err(CodexRoutingCompileError {
            code: match warning.code.as_str() {
                "selected_model_unavailable" => "selected_model_missing",
                _ => "alias_target_missing",
            }
            .to_string(),
            message: warning.message.clone(),
        });
    }
    Ok(compiled)
}

fn route_display(route: &CodexRoutingRouteV2, provider: Option<&Provider>) -> String {
    let label = route
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .or_else(|| {
            provider.and_then(|provider| {
                (!provider.name.trim().is_empty()).then_some(provider.name.trim())
            })
        });
    match label {
        Some(label) if !label.eq_ignore_ascii_case(route.id.trim()) => {
            format!("`{label}` (id `{}`)", route.id)
        }
        _ => format!("`{}`", route.id),
    }
}

fn provider_display(provider: &Provider) -> String {
    match provider.name.trim() {
        name if !name.is_empty() && !name.eq_ignore_ascii_case(provider.id.trim()) => {
            format!("`{name}` (id `{}`)", provider.id)
        }
        _ => format!("`{}`", provider.id),
    }
}

fn provider_model_entries(provider: &Provider) -> Result<Vec<&Value>, CodexRoutingCompileError> {
    let models =
        catalog_models(&provider.settings_config).ok_or_else(|| CodexRoutingCompileError {
            code: "target_provider_catalog_unavailable".to_string(),
            message: format!(
                "provider {} has no usable model catalog",
                provider_display(provider)
            ),
        })?;
    Ok(models
        .iter()
        .filter(|model| model.get("enabled").and_then(Value::as_bool) != Some(false))
        .collect())
}

fn model_name(model_entry: &Value) -> Option<String> {
    model_entry
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
}

fn upstream_model(model_entry: &Value, canonical_model: &str) -> String {
    string_field(model_entry, &["upstreamModel", "upstream_model"])
        .unwrap_or(canonical_model)
        .to_string()
}

fn model_display_name(model_entry: &Value, canonical_model: &str) -> String {
    string_field(model_entry, &["displayName", "display_name"])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| canonical_model.to_string())
}

fn apply_router_model_order(plan: &CodexRoutingConfigV2, models: &mut [CompiledCodexModel]) {
    // Provider identity and group order come from the current enabled routes,
    // not display-name suffixes or a stale flattened modelOrder snapshot. A
    // provider targeted by several routes still owns one contiguous block.
    let mut provider_ranks = HashMap::new();
    for (rank, route) in plan
        .routes
        .iter()
        .enumerate()
        .filter(|(_, route)| route.enabled)
    {
        provider_ranks
            .entry(route.target_provider_id.as_str())
            .or_insert(rank);
    }
    let order = plan
        .extensions
        .get("modelOrder")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let visible = models
        .iter()
        .map(|model| model.visible_model.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut ranks = HashMap::new();
    for (rank, id) in order
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .enumerate()
    {
        let key = id.to_ascii_lowercase();
        if visible.contains(&key) {
            ranks.entry(key).or_insert(rank);
        }
    }
    for (rank, id) in order
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .enumerate()
    {
        let key = id.to_ascii_lowercase();
        if key.is_empty() || visible.contains(&key) {
            continue;
        }
        let identities = models
            .iter()
            .filter(|model| {
                model.canonical_model.eq_ignore_ascii_case(&key)
                    || model.upstream_model.eq_ignore_ascii_case(&key)
            })
            .collect::<Vec<_>>();
        let suffix_matches = models
            .iter()
            .filter(|model| {
                let source = if model.target_provider_name.trim().is_empty() {
                    &model.target_provider_id
                } else {
                    &model.target_provider_name
                };
                let suffix = label_suffix(source);
                suffix.len() >= 2
                    && key.strip_suffix(&format!("-{suffix}")).is_some_and(|stem| {
                        model.canonical_model.eq_ignore_ascii_case(stem)
                            || model.upstream_model.eq_ignore_ascii_case(stem)
                    })
            })
            .collect::<Vec<_>>();
        let matches = if identities.len() == 1 {
            &identities
        } else {
            &suffix_matches
        };
        if let [model] = matches.as_slice() {
            ranks
                .entry(model.visible_model.to_ascii_lowercase())
                .or_insert(rank);
        }
    }
    models.sort_by_key(|model| {
        (
            provider_ranks
                .get(model.target_provider_id.as_str())
                .copied()
                .unwrap_or(usize::MAX),
            ranks
                .get(&model.visible_model.to_ascii_lowercase())
                .copied()
                .unwrap_or(usize::MAX),
        )
    });
    // A reset order remains implicit; do not reintroduce provider-local saved
    // sort indexes as a competing Router order. Stable grouping alone is
    // represented by the canonical compiled array.
    if !ranks.is_empty() {
        for (index, model) in models.iter_mut().enumerate() {
            model.sort_index = Some(index);
        }
    }
}

/// A preference selects among declared efforts; it must never invent a tier.
pub(crate) fn supported_router_default_effort(
    plan: &CodexRoutingConfigV2,
    models: &[CompiledCodexModel],
) -> Option<String> {
    let requested = plan.extensions.get("defaultReasoningEffort")?.as_str()?;
    let requested_effort = requested.parse::<CodexReasoningEffort>().ok()?;
    let reasoning = models.first()?.capability_summary.reasoning.as_ref()?;
    if requested_effort == CodexReasoningEffort::Ultra {
        if plan.subagent_version.as_deref() == Some("v1") {
            return None;
        }
        let capability: CodexModelReasoningCapability =
            serde_json::from_value(reasoning.clone()).ok()?;
        return resolve_subagent_reasoning_capability(Some(&capability))
            .codex_selectable_efforts
            .contains(&requested_effort)
            .then(|| requested.to_string());
    }
    reasoning
        .get("supportedEfforts")?
        .as_array()?
        .iter()
        .any(|effort| effort.as_str() == Some(requested))
        .then(|| requested.to_string())
}

fn canonical_collision_counts(candidates: &[ModelCandidate<'_>]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for candidate in candidates {
        *counts
            .entry(candidate.canonical_model.to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    counts
}

fn canonical_owner_counts(candidates: &[ModelCandidate<'_>]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for candidate in candidates {
        if is_canonical_provider(candidate.provider) {
            *counts
                .entry(candidate.canonical_model.to_ascii_lowercase())
                .or_insert(0) += 1;
        }
    }
    counts
}

fn automatic_visible_model(
    candidate: &ModelCandidate<'_>,
    collision_count: usize,
    canonical_owner_count: usize,
) -> String {
    if collision_count <= 1
        || (canonical_owner_count == 1 && is_canonical_provider(candidate.provider))
    {
        return candidate.visible_model.clone();
    }
    format!(
        "{}-{}",
        candidate.visible_model,
        provider_name_suffix(candidate.provider)
    )
}

fn is_canonical_provider(provider: &Provider) -> bool {
    if provider.id.eq_ignore_ascii_case("codex-official")
        || provider.category.as_deref() == Some("official")
    {
        return true;
    }
    let identity = format!("{} {}", provider.id, provider.name).to_ascii_lowercase();
    if identity.contains("openai") && identity.contains("official") {
        return true;
    }
    let provider_type = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("providerType")
                .or_else(|| provider.settings_config.get("provider_type"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default();
    provider_type.eq_ignore_ascii_case("codex_oauth")
        || provider_connection_url(provider)
            .is_some_and(|url| url.contains("chatgpt.com/backend-api/codex"))
}

fn provider_name_suffix(provider: &Provider) -> String {
    let source = if provider.name.trim().is_empty() {
        provider.id.as_str()
    } else {
        provider.name.as_str()
    };
    label_suffix(source)
}

fn label_suffix(source: &str) -> String {
    let mut suffix = String::new();
    let mut previous_dash = false;
    for character in source.trim().chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            suffix.push(character);
            previous_dash = false;
        } else if !previous_dash && !suffix.is_empty() {
            suffix.push('-');
            previous_dash = true;
        }
    }
    while suffix.ends_with('-') {
        suffix.pop();
    }
    if suffix.is_empty() {
        "provider".to_string()
    } else {
        suffix
    }
}

fn unique_visible_model(
    requested: &str,
    provider: &Provider,
    route_id: &str,
    used: &mut HashSet<String>,
    warnings: &mut Vec<CompilerWarning>,
) -> String {
    let requested = requested.trim();
    let requested_key = requested.to_ascii_lowercase();
    if used.insert(requested_key) {
        return requested.to_string();
    }
    let base = format!("{}-{}", requested, provider_name_suffix(provider));
    let mut candidate = base.clone();
    let mut index = 2;
    while !used.insert(candidate.to_ascii_lowercase()) {
        candidate = format!("{base}-{index}");
        index += 1;
    }
    warnings.push(CompilerWarning {
        code: "visible_model_collision_resolved".to_string(),
        route_id: Some(route_id.to_string()),
        message: format!("visible model `{requested}` was renamed to `{candidate}`"),
    });
    candidate
}

fn effective_api_format(provider: &Provider, model_entry: &Value) -> (String, String) {
    if let Some(format) = string_field(model_entry, &["apiFormat", "api_format"]) {
        return (normalize_api_format(format), "provider_model".to_string());
    }
    if let Some(format) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| string_field(&provider.settings_config, &["apiFormat", "api_format"]))
    {
        return (normalize_api_format(format), "provider".to_string());
    }
    ("openai_chat".to_string(), "default".to_string())
}

fn normalize_api_format(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        "openai_chat".to_string()
    } else {
        normalized
    }
}

fn effective_context_window(
    provider: &Provider,
    model_entry: &Value,
    resolve_official: impl FnOnce(&str, Option<u64>) -> Option<(u64, &'static str)>,
) -> (Option<u64>, String) {
    let (mut context_window, mut context_window_source) = value_with_source(
        crate::codex_context::explicit_context_window(
            model_entry,
            &["contextWindow", "context_window"],
        ),
        crate::codex_context::explicit_context_window(
            &provider.settings_config,
            &[
                "contextWindow",
                "context_window",
                "modelContextWindow",
                "model_context_window",
            ],
        ),
    );
    if context_window.is_none() {
        let model = string_field(model_entry, &["upstreamModel", "upstream_model"])
            .or_else(|| string_field(model_entry, &["model", "id", "slug"]))
            .unwrap_or("");
        let maximum = crate::codex_context::explicit_context_window(
            model_entry,
            &["maxContextWindow", "max_context_window"],
        );
        if let Some((window, source)) = resolve_official(model, maximum) {
            context_window = Some(window);
            context_window_source = source.to_string();
        }
    }
    (context_window, context_window_source)
}

fn effective_capability_summary(
    provider: &Provider,
    model_entry: &Value,
    (reasoning, reasoning_source): (Option<Value>, String),
    api_format: &str,
    platform: Option<&str>,
    (context_window, context_window_source): (Option<u64>, String),
) -> CodexModelCapabilitySummary {
    let (input_modalities, input_modalities_source) = value_with_source(
        model_input_modalities(model_entry),
        string_array_field(
            &provider.settings_config,
            &["inputModalities", "input_modalities"],
        ),
    );
    let declared_model_reasoning = value_field(
        model_entry,
        &["reasoning", "codexChatReasoning", "codex_chat_reasoning"],
    )
    .filter(|value| !value.is_null())
    .cloned();
    // Keep a sanitized copy of an otherwise-unparseable model declaration in
    // the compile diagnostic. It remains separate from `reasoning`, so the
    // invalid declaration can never become a routable picker capability.
    let declared_reasoning_diagnostic = reasoning
        .is_none()
        .then(|| {
            declared_model_reasoning.and_then(|declared| sanitize_reasoning_diagnostic(&declared))
        })
        .flatten();
    let provider_cache = value_field(&provider.settings_config, &["codexCache", "codex_cache"])
        .cloned()
        .or_else(|| {
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.codex_cache.as_ref())
                .and_then(|cache| serde_json::to_value(cache).ok())
        });
    let (codex_cache, codex_cache_source) = value_with_source(
        value_field(model_entry, &["codexCache", "codex_cache"]).cloned(),
        provider_cache,
    );

    let (reasoning_summary_format, default_reasoning_summary) =
        effective_reasoning_summary_metadata(model_entry, api_format, platform);
    let codex_ultra = effective_codex_ultra_overlay(model_entry, reasoning.as_ref());

    CodexModelCapabilitySummary {
        context_window,
        input_modalities: input_modalities.unwrap_or_default(),
        reasoning: reasoning.map(|value| sanitize_capability_value(&value)),
        declared_reasoning_diagnostic,
        codex_cache: codex_cache.map(|value| sanitize_capability_value(&value)),
        supports_parallel_tool_calls: bool_field(
            model_entry,
            &["supportsParallelToolCalls", "supports_parallel_tool_calls"],
        ),
        base_instructions: string_field(model_entry, &["baseInstructions", "base_instructions"])
            .map(ToString::to_string),
        codex_ultra,
        reasoning_summary_format,
        default_reasoning_summary,
        context_window_source,
        input_modalities_source,
        reasoning_source,
        codex_cache_source,
    }
}

/// Keep the top-level catalog overlay consistent with the resolved capability.
/// Legacy automatic Sublyx rows used `xhigh` for Ultra before native `max` was
/// exposed. The resolver repairs that target, so the projection must repair the
/// matching raw overlay while retaining explicit user selections verbatim.
fn effective_codex_ultra_overlay(model_entry: &Value, reasoning: Option<&Value>) -> Option<Value> {
    let mut overlay =
        value_field(model_entry, &["codexUltra", "codex_ultra"]).map(sanitize_capability_value)?;
    let Some(overlay_object) = overlay.as_object_mut() else {
        return Some(overlay);
    };
    let is_legacy_automatic_target = overlay_object.get("enabled").and_then(Value::as_bool)
        == Some(true)
        && overlay_object.get("providerEffort").and_then(Value::as_str) == Some("xhigh")
        && overlay_object
            .get("providerEffortSource")
            .and_then(Value::as_str)
            != Some("user");
    if !is_legacy_automatic_target {
        return Some(overlay);
    }

    let resolved_native_max = reasoning
        .and_then(|value| {
            value
                .get("codexUltraOrchestration")
                .or_else(|| value.get("codex_ultra_orchestration"))
        })
        .and_then(Value::as_object)
        .is_some_and(|ultra| {
            ultra.get("enabled").and_then(Value::as_bool) == Some(true)
                && ultra.get("providerEffort").and_then(Value::as_str) == Some("max")
        });
    if resolved_native_max {
        overlay_object.insert("providerEffort".to_string(), Value::String("max".into()));
    }
    Some(overlay)
}

/// Publish only what the shared resolver recognizes as a model capability.
/// Legacy transport settings belong to the request adapter, not the catalog.
fn effective_reasoning_capability(
    provider: &Provider,
    model_entry: &Value,
    catalog: &CatalogModelIndex<'_>,
    platform: Option<&str>,
    library: Option<&crate::reasoning_capabilities::catalog::CapabilityLibrary>,
    official_models: &[Value],
) -> (Option<Value>, String) {
    #[cfg(test)]
    MODEL_CAPABILITY_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    let canonical_model = string_field(model_entry, &["model", "id", "slug"]).unwrap_or("");
    let resolved =
        crate::reasoning_capabilities::resolve_codex_model_capability_for_indexed_provider(
            provider,
            catalog,
            platform,
            canonical_model,
            library,
            official_models,
        );

    if let Some(capability) = resolved.capability {
        let source = match resolved.source {
            crate::reasoning_capabilities::CapabilitySource::UserConfig => {
                "provider_model".to_string()
            }
            source => source.as_str().to_string(),
        };
        return (serde_json::to_value(capability).ok(), source);
    }

    (None, "unknown".to_string())
}

pub(crate) const REASONING_SUMMARY_PICKER_FIELDS: [[&str; 2]; 2] = [
    ["reasoningSummaryFormat", "reasoning_summary_format"],
    ["defaultReasoningSummary", "default_reasoning_summary"],
];

pub(crate) fn declared_reasoning_summary_field<'a>(
    model: &'a Value,
    fields: [&str; 2],
) -> Option<&'a str> {
    fields.into_iter().find_map(|field| {
        model
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

/// Preserve the Codex picker metadata that distinguishes native raw reasoning
/// from a generated summary. Older DeepSeek provider rows predate these fields,
/// but the official DeepSeek Responses endpoint is an authoritative source for
/// the same declaration and is safe to recognize by exact host plus transport.
fn effective_reasoning_summary_metadata(
    model_entry: &Value,
    api_format: &str,
    platform: Option<&str>,
) -> (Option<String>, Option<String>) {
    let [format, default_summary] = REASONING_SUMMARY_PICKER_FIELDS.map(|fields| {
        declared_reasoning_summary_field(model_entry, fields).map(ToString::to_string)
    });
    if format.is_some() || default_summary.is_some() {
        return (format, default_summary);
    }

    let model = string_field(model_entry, &["model", "id", "slug"])
        .unwrap_or_default()
        .to_ascii_lowercase();
    let official_deepseek_responses = api_format == "openai_responses"
        && platform == Some("deepseek")
        && model.starts_with("deepseek");
    if official_deepseek_responses {
        return (Some("experimental".to_string()), Some("none".to_string()));
    }

    (None, None)
}

fn model_input_modalities(model_entry: &Value) -> Option<Vec<String>> {
    use crate::model_capabilities::{
        codex_catalog_capabilities_are_text_only, codex_catalog_model_capabilities,
    };

    let capabilities = codex_catalog_model_capabilities(model_entry);
    let text_only = codex_catalog_capabilities_are_text_only(capabilities)
        .or_else(|| codex_catalog_capabilities_are_text_only(model_entry));
    let modality_fields = ["inputModalities", "input_modalities"];
    let mut modalities = string_array_field(model_entry, &modality_fields)
        .or_else(|| string_array_field(capabilities, &modality_fields));
    if let (Some(true), Some(modalities)) = (text_only, modalities.as_mut()) {
        // Preserve other declared modalities when the Codex image flag excludes images.
        modalities.retain(|modality| !modality.eq_ignore_ascii_case("image"));
    }

    modalities.filter(|items| !items.is_empty()).or_else(|| {
        text_only.map(|text_only| {
            if text_only {
                vec!["text".to_string()]
            } else {
                vec!["text".to_string(), "image".to_string()]
            }
        })
    })
}

fn sanitize_capability_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !capability_key_is_sensitive(key))
                .map(|(key, value)| (key.clone(), sanitize_capability_value(value)))
                .collect(),
        ),
        Value::Array(values) => {
            Value::Array(values.iter().map(sanitize_capability_value).collect())
        }
        _ => value.clone(),
    }
}

/// Keep malformed reasoning declarations useful for diagnostics without
/// serializing arbitrary provider metadata. This is intentionally narrower
/// than the generic capability sanitizer: only protocol fields and their
/// allowlisted enum values are retained.
fn sanitize_reasoning_diagnostic(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut diagnostic = Map::new();

    for key in ["schemaVersion", "schema_version"] {
        if let Some(version) = object.get(key).and_then(Value::as_u64) {
            diagnostic.insert(key.to_string(), Value::from(version));
        }
    }
    for key in ["supportStatus", "support_status"] {
        if let Some(status) = object
            .get(key)
            .and_then(Value::as_str)
            .and_then(safe_support_status)
        {
            diagnostic.insert(key.to_string(), Value::String(status.to_string()));
        }
    }
    for key in ["controlKind", "control_kind"] {
        if let Some(kind) = object
            .get(key)
            .and_then(Value::as_str)
            .and_then(safe_control_kind)
        {
            diagnostic.insert(key.to_string(), Value::String(kind.to_string()));
        }
    }
    for key in ["supported", "disableAllowed", "disable_allowed"] {
        if let Some(value) = object.get(key).and_then(Value::as_bool) {
            diagnostic.insert(key.to_string(), Value::Bool(value));
        }
    }
    for key in ["supportedEfforts", "supported_efforts"] {
        if let Some(efforts) = object.get(key).and_then(safe_effort_array) {
            diagnostic.insert(key.to_string(), Value::Array(efforts));
        }
    }
    for key in ["defaultEffort", "default_effort"] {
        if let Some(effort) = object.get(key).and_then(safe_effort) {
            diagnostic.insert(key.to_string(), Value::String(effort));
        }
    }
    for key in [
        "reasoningFormat",
        "reasoning_format",
        "upstreamFormat",
        "upstream_format",
    ] {
        if let Some(format) = object.get(key).and_then(safe_wire_format) {
            diagnostic.insert(key.to_string(), Value::String(format));
        }
    }
    for key in [
        "reasoningParameter",
        "reasoning_parameter",
        "upstreamParameter",
        "upstream_parameter",
    ] {
        if let Some(parameter) = object.get(key).and_then(safe_wire_parameter) {
            diagnostic.insert(key.to_string(), Value::String(parameter));
        }
    }
    for key in ["outputFormat", "output_format"] {
        if let Some(format) = object.get(key).and_then(safe_wire_format) {
            diagnostic.insert(key.to_string(), Value::String(format));
        }
    }
    for key in ["upstream"] {
        if let Some(upstream) = object.get(key).and_then(sanitize_reasoning_upstream) {
            diagnostic.insert(key.to_string(), upstream);
        }
    }
    for key in ["codexUltraOrchestration", "codex_ultra_orchestration"] {
        if let Some(enabled) = object
            .get(key)
            .and_then(Value::as_object)
            .and_then(|value| value.get("enabled"))
            .and_then(Value::as_bool)
        {
            diagnostic.insert(key.to_string(), json!({ "enabled": enabled }));
        }
    }

    (!diagnostic.is_empty()).then_some(Value::Object(diagnostic))
}

fn sanitize_reasoning_upstream(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut upstream = Map::new();
    if let Some(format) = object.get("format").and_then(safe_wire_format) {
        upstream.insert("format".to_string(), Value::String(format));
    }
    if let Some(parameter) = object.get("parameter").and_then(safe_wire_parameter) {
        upstream.insert("parameter".to_string(), Value::String(parameter));
    }
    for key in ["effortMap", "effort_map"] {
        if let Some(map) = object.get(key).and_then(safe_effort_map) {
            upstream.insert(key.to_string(), map);
        }
    }
    (!upstream.is_empty()).then_some(Value::Object(upstream))
}

fn safe_effort(value: &Value) -> Option<String> {
    let effort = value.as_str()?.trim().to_ascii_lowercase();
    matches!(
        effort.as_str(),
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
    .then_some(effort)
}

fn safe_effort_array(value: &Value) -> Option<Vec<Value>> {
    let values = value.as_array()?;
    values
        .iter()
        .map(safe_effort)
        .map(|effort| effort.map(Value::String))
        .collect()
}

fn safe_effort_map(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let mut map = Map::new();
    for (source, target) in object {
        let Some(source) = safe_effort(&Value::String(source.clone())) else {
            continue;
        };
        let Some(target) = safe_effort(target) else {
            continue;
        };
        map.insert(source, Value::String(target));
    }
    Some(Value::Object(map))
}

fn safe_support_status(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "confirmed_supported" => Some("confirmed_supported"),
        "confirmed_unsupported" => Some("confirmed_unsupported"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

fn safe_control_kind(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => Some("none"),
        "boolean" => Some("boolean"),
        "graded" => Some("graded"),
        "budget" => Some("budget"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

fn safe_wire_format(value: &Value) -> Option<String> {
    let format = value.as_str()?.trim().to_ascii_lowercase();
    matches!(
        format.as_str(),
        "auto"
            | "text"
            | "summary"
            | "object"
            | "reasoning_object"
            | "string"
            | "boolean"
            | "none"
            | "budget"
    )
    .then_some(format)
}

fn safe_wire_parameter(value: &Value) -> Option<String> {
    let parameter = value.as_str()?.trim().to_ascii_lowercase();
    matches!(
        parameter.as_str(),
        "reasoning"
            | "reasoning.effort"
            | "reasoning_effort"
            | "enable_thinking"
            | "thinking"
            | "thinking_budget"
            | "max_tokens"
            | "reasoning.max_tokens"
            | "none"
    )
    .then_some(parameter)
}

fn capability_key_is_sensitive(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    matches!(
        normalized.as_str(),
        "auth" | "authorization" | "cookie" | "credentials" | "headers" | "promptcachekey"
    ) || normalized.ends_with("apikey")
        || normalized.ends_with("password")
        || normalized.ends_with("secret")
        || normalized.ends_with("token")
}

fn value_with_source<T>(model: Option<T>, provider: Option<T>) -> (Option<T>, String) {
    if let Some(value) = model {
        return (Some(value), "provider_model".to_string());
    }
    if let Some(value) = provider {
        return (Some(value), "provider".to_string());
    }
    (None, "unknown".to_string())
}

fn string_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| value.get(*name).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn value_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names.iter().find_map(|name| value.get(*name))
}

fn bool_field(value: &Value, names: &[&str]) -> Option<bool> {
    value_field(value, names).and_then(Value::as_bool)
}

fn string_array_field(value: &Value, names: &[&str]) -> Option<Vec<String>> {
    let values = value_field(value, names)?.as_array()?;
    let values = values
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    (!values.is_empty()).then_some(values)
}

fn dependency_fingerprint(
    plan: &CodexRoutingConfigV2,
    providers: &HashMap<String, Provider>,
    model_catalog: &[CompiledCodexModel],
) -> Result<String, CodexRoutingCompileError> {
    let mut provider_dependencies = BTreeMap::new();
    for route in &plan.routes {
        let Some(provider) = providers.get(&route.target_provider_id) else {
            continue;
        };
        provider_dependencies.insert(
            provider.id.clone(),
            json!({
                "id": provider.id,
                "name": provider.name,
                "category": provider.category,
                "connectionUrl": provider_connection_url(provider),
                "apiFormat": provider.meta.as_ref().and_then(|meta| meta.api_format.as_deref())
                    .or_else(|| string_field(&provider.settings_config, &["apiFormat", "api_format"])),
                "authOwner": provider_auth_owner(provider),
            }),
        );
    }
    let safe_plan = json!({
        "schemaVersion": plan.schema_version,
        "enabled": plan.enabled,
        "defaultRouteId": plan.default_route_id,
        "modelOrder": plan.extensions.get("modelOrder"),
        "modelDisplayStyle": plan.extensions.get("modelDisplayStyle"),
        "defaultReasoningEffort": plan.extensions.get("defaultReasoningEffort"),
        "subagentReasoningEffort": plan.extensions.get("subagentReasoningEffort")
            .and_then(Value::as_str).unwrap_or("high"),
        "spawnAgentModels": plan.spawn_agent_models,
        "routes": plan.routes,
    });
    let effective_models =
        serde_json::to_value(model_catalog).map_err(|error| CodexRoutingCompileError {
            code: "compiler_serialization_failed".to_string(),
            message: error.to_string(),
        })?;
    let effective_model_order = model_catalog
        .iter()
        .map(|model| {
            json!({
                "model": model.visible_model,
                "targetProviderId": model.target_provider_id,
                "sortIndex": model.sort_index,
            })
        })
        .collect::<Vec<_>>();
    let input = json!({
        "plan": safe_plan,
        "providers": provider_dependencies,
        "effectiveModels": effective_models,
        "effectiveModelOrder": effective_model_order,
    });
    Ok(short_sha256_hex(canonical_json_string(&input).as_bytes()))
}

fn provider_connection_url(provider: &Provider) -> Option<String> {
    crate::reasoning_capabilities::provider_metadata::base_url_from_settings(
        &provider.settings_config,
    )
}

fn provider_auth_owner(provider: &Provider) -> Value {
    let mut owner = Map::new();
    if let Some(binding) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.auth_binding.as_ref())
        .and_then(|binding| serde_json::to_value(binding).ok())
        .and_then(|value| value.as_object().cloned())
    {
        for key in ["source", "authProvider", "accountId"] {
            if let Some(value) = binding.get(key) {
                owner.insert(key.to_string(), value.clone());
            }
        }
    }
    if let Some(provider_type) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
    {
        owner.insert("providerType".to_string(), json!(provider_type));
    }
    Value::Object(owner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_multirouter::schema::{
        CodexModelSelection, CodexRouteAuthPolicy, CodexRoutingConfigV2, CodexRoutingRouteV2,
    };
    use crate::provider::CodexChatReasoningConfig;
    use crate::{Provider, ProviderMeta};
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, HashMap};

    fn model_capability_summary(
        provider: &Provider,
        model_entry: &Value,
        official_models: &[Value],
    ) -> CodexModelCapabilitySummary {
        let catalog = CatalogModelIndex::new(&provider.settings_config);
        let platform = crate::reasoning_capabilities::provider_metadata::detect_platform(provider);
        let library = crate::reasoning_capabilities::catalog::global_library();
        let context_window = effective_context_window(provider, model_entry, |model, maximum| {
            if !crate::codex_config::codex_provider_record_is_official(provider) {
                return None;
            }
            let models = crate::codex_context::trusted_official_models(provider);
            crate::codex_context::resolved_from_models(model, maximum, &models)
        });
        effective_capability_summary(
            provider,
            model_entry,
            effective_reasoning_capability(
                provider,
                model_entry,
                &catalog,
                platform,
                library.as_deref(),
                official_models,
            ),
            &effective_api_format(provider, model_entry).0,
            platform,
            context_window,
        )
    }

    fn reasoning_summary_metadata(
        provider: &Provider,
        model_entry: &Value,
    ) -> (Option<String>, Option<String>) {
        effective_reasoning_summary_metadata(
            model_entry,
            &effective_api_format(provider, model_entry).0,
            crate::reasoning_capabilities::provider_metadata::detect_platform(provider),
        )
    }

    fn provider(id: &str, name: &str, api_format: &str, models: Value) -> Provider {
        let mut provider = Provider::with_id(
            id.to_string(),
            name.to_string(),
            json!({
                "apiFormat": api_format,
                "apiKey": format!("secret-{id}"),
                "baseUrl": format!("https://{id}.example/v1"),
                "modelCatalog": {"models": models}
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            api_format: Some(api_format.to_string()),
            ..Default::default()
        });
        provider
    }

    #[test]
    fn compiler_provider_connection_url_follows_canonical_alias_precedence() {
        let sublyx = "https://api.sublyx.org/v1";
        let openrouter = "https://openrouter.ai/api/v1";
        let fixtures = [
            json!({"base_url": " ", "baseURL": sublyx}),
            json!({"baseURL": sublyx}),
            json!({"base_url": openrouter, "baseUrl": sublyx}),
            json!({"baseUrl": " ", "base_url": sublyx}),
            json!({"base_url": 42, "baseURL": sublyx}),
            json!({
                "base_url": " ",
                "baseURL": sublyx,
                "config": "model_provider = \"active\"\n[model_providers.active]\nbase_url = \"https://openrouter.ai/api/v1\"\n"
            }),
        ];
        for settings in fixtures {
            let mut source = provider("gateway", "Gateway", "openai_responses", json!([]));
            source.settings_config = settings;
            let canonical =
                crate::reasoning_capabilities::provider_metadata::base_url_from_settings(
                    &source.settings_config,
                );
            assert!(
                canonical.is_some(),
                "fixture must declare a usable endpoint"
            );
            assert_eq!(provider_connection_url(&source), canonical);
        }
    }

    #[test]
    fn compiler_reasoning_summary_requires_exact_deepseek_transport() {
        let entry = json!({"model": "deepseek-v4-flash"});
        let mut source = provider("gateway", "DeepSeek Gateway", "openai_responses", json!([]));
        for endpoint in [
            "https://api.deepseek.com.example/v1",
            "https://gateway.example/api.deepseek.com/v1",
            "https://gateway.example/v1?provider=api.deepseek.com",
            "https://api.deepseek.com@gateway.example/v1",
            "ftp://api.deepseek.com/v1",
        ] {
            source.settings_config["baseUrl"] = json!(endpoint);
            assert_eq!(
                reasoning_summary_metadata(&source, &entry),
                (None, None),
                "{endpoint} must not acquire official DeepSeek summary metadata"
            );
        }
        for endpoint in [
            "https://api.deepseek.com/v1",
            "https://API.DEEPSEEK.COM./v1",
        ] {
            source.settings_config["baseUrl"] = json!(endpoint);
            assert_eq!(
                reasoning_summary_metadata(&source, &entry),
                (Some("experimental".into()), Some("none".into()))
            );
        }
        source.meta.as_mut().unwrap().api_format = Some("openai_chat".into());
        assert_eq!(reasoning_summary_metadata(&source, &entry), (None, None));
    }

    #[test]
    fn compiler_reasoning_summary_preserves_explicit_metadata() {
        let source = provider("gateway", "Gateway", "openai_responses", json!([]));
        for entry in [
            json!({"model": "deepseek-v4-flash", "reasoningSummaryFormat": "concise", "defaultReasoningSummary": "auto"}),
            json!({"model": "deepseek-v4-flash", "reasoning_summary_format": "concise", "default_reasoning_summary": "auto"}),
        ] {
            assert_eq!(
                reasoning_summary_metadata(&source, &entry),
                (Some("concise".into()), Some("auto".into()))
            );
        }
    }

    fn context_oauth_provider(id: &str, account: &str, models: Value) -> Provider {
        let mut provider = provider(id, "Managed OAuth", "openai_responses", models);
        provider.category = Some("custom".into());
        let meta = provider.meta.as_mut().unwrap();
        meta.provider_type = Some("codex_oauth".into());
        meta.auth_binding = Some(crate::provider::AuthBinding {
            source: crate::provider::AuthBindingSource::ManagedAccount,
            auth_provider: Some("codex_oauth".into()),
            account_id: Some(account.into()),
        });
        provider
    }

    #[test]
    fn compiler_route_account_override_rechecks_context_without_changing_provider_inventory() {
        let suffix = uuid::Uuid::new_v4();
        let model = format!("route-bound-{suffix}");
        let account_a = format!("route-a-{suffix}");
        let account_b = format!("route-b-{suffix}");
        let snapshot = |default, maximum| {
            [crate::services::model_fetch::FetchedModel {
                id: model.clone(),
                context_window: default,
                max_context_window: maximum,
                ..Default::default()
            }]
        };
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_a,
            &snapshot(Some(272000), Some(1000000)),
        );
        let provider = context_oauth_provider(
            "managed-route",
            &account_a,
            json!([
                {"model":"visible-alias", "upstreamModel":model, "contextWindow":1000000},
                {"model":"excluded", "upstreamModel":"unused", "contextWindow":2000000, "enabled":false}
            ]),
        );
        let before = provider.settings_config.clone();
        let mut route = route("managed", &provider.id, CodexModelSelection::All);
        route.auth_policy = CodexRouteAuthPolicy {
            source: crate::codex_multirouter::schema::CodexRouteAuthSource::ManagedCodexOauth,
            account_id: Some(account_b.clone()),
        };
        let routing_plan = plan(vec![route.clone()]);
        let providers = HashMap::from([(provider.id.clone(), provider.clone())]);
        for maximum in [None, Some(872000)] {
            crate::services::codex_oauth_models::record_authenticated_model_limits(
                &account_b,
                &snapshot(Some(128000), maximum),
            );
            let error = compile_v2(&routing_plan, &providers)
                .expect_err("route B cannot inherit account A's enlarged context");
            assert_eq!(error.code, "route_auth_context_unverified");
        }
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_b,
            &snapshot(None, Some(1000000)),
        );
        let compiled = compile_v2(&routing_plan, &providers).unwrap();
        assert_eq!(compiled.model_catalog.len(), 1);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window,
            Some(1000000),
            "an explicit context may use B's authenticated maximum without inventing a default"
        );
        assert_eq!(providers[&provider.id].settings_config, before);

        let mut canonical = provider.clone();
        canonical.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.into();
        canonical.category = Some("official".into());
        canonical.meta.as_mut().unwrap().codex_official_auth =
            Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
                account_id: Some(account_a),
            });
        route.target_provider_id = canonical.id.clone();
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_b,
            &snapshot(Some(128000), None),
        );
        let compiled = compile(&plan(vec![route]), [canonical]);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window,
            Some(1000000),
            "canonical Official keeps provider-owned account A over route B"
        );
    }

    #[test]
    fn compiler_route_defaults_follow_selected_account_and_pool_without_maximum_promotion() {
        let suffix = uuid::Uuid::new_v4();
        let model = format!("route-default-{suffix}");
        let account_a = format!("default-a-{suffix}");
        let account_b = format!("default-b-{suffix}");
        let snapshot = |default, maximum| {
            [crate::services::model_fetch::FetchedModel {
                id: model.clone(),
                context_window: default,
                max_context_window: maximum,
                ..Default::default()
            }]
        };
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_a,
            &snapshot(Some(600000), Some(1000000)),
        );
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_b,
            &snapshot(Some(128000), Some(256000)),
        );
        let provider = context_oauth_provider(
            "managed-defaults",
            &account_a,
            json!([{"model":"visible-alias", "upstreamModel":model}]),
        );
        let before = provider.settings_config.clone();
        let mut route = route("managed", &provider.id, CodexModelSelection::All);
        route.auth_policy = CodexRouteAuthPolicy {
            source: crate::codex_multirouter::schema::CodexRouteAuthSource::ManagedCodexOauth,
            account_id: Some(account_b.clone()),
        };
        let compiled = compile(&plan(vec![route.clone()]), [provider.clone()]);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window,
            Some(128000)
        );
        assert_eq!(
            compiled.model_catalog[0]
                .capability_summary
                .context_window_source,
            "account_directory"
        );
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account_b,
            &snapshot(None, Some(1000000)),
        );
        let compiled = compile(&plan(vec![route.clone()]), [provider.clone()]);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window, None,
            "B maximum-only response cannot become the default"
        );
        route.auth_policy.account_id = Some(format!("unknown-{suffix}"));
        let compiled = compile(&plan(vec![route.clone()]), [provider.clone()]);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window,
            None
        );
        route.auth_policy = CodexRouteAuthPolicy {
            source: crate::codex_multirouter::schema::CodexRouteAuthSource::AccountPool,
            account_id: None,
        };
        let compiled = compile(&plan(vec![route.clone()]), [provider.clone()]);
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window, None,
            "pool cannot inherit fixed account A's context default"
        );
        let mut enlarged = provider.clone();
        enlarged.settings_config["modelCatalog"]["models"][0]["contextWindow"] = json!(1000000);
        for source in [
            crate::codex_multirouter::schema::CodexRouteAuthSource::AccountPool,
            crate::codex_multirouter::schema::CodexRouteAuthSource::NativeCodexAuth,
        ] {
            route.auth_policy = CodexRouteAuthPolicy {
                source,
                account_id: None,
            };
            let error = compile_v2(
                &plan(vec![route.clone()]),
                &HashMap::from([(enlarged.id.clone(), enlarged.clone())]),
            )
            .unwrap_err();
            assert_eq!(error.code, "route_auth_context_unverified");
        }
        let mut third_party = enlarged.clone();
        third_party.meta.as_mut().unwrap().provider_type = None;
        third_party.meta.as_mut().unwrap().auth_binding = None;
        let error = compile_v2(
            &plan(vec![route]),
            &HashMap::from([(third_party.id.clone(), third_party)]),
        )
        .unwrap_err();
        assert_eq!(
            error.code, "route_auth_context_unverified",
            "custom category native route still uses the real Desktop trust boundary"
        );
        assert_eq!(provider.settings_config, before);
    }

    #[test]
    fn compiler_official_context_uses_selected_account_alias_and_keeps_explicit_precedence() {
        let account = format!("compiler-context-{}", uuid::Uuid::new_v4());
        crate::services::codex_oauth_models::record_authenticated_model_limits(
            &account,
            &[crate::services::model_fetch::FetchedModel {
                id: "wire".into(),
                context_window: Some(272000),
                max_context_window: Some(1000000),
                ..Default::default()
            }],
        );
        let mut provider = provider(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID,
            "Official",
            "openai_responses",
            json!([]),
        );
        provider.category = Some("official".into());
        provider.meta.as_mut().unwrap().codex_official_auth =
            Some(crate::provider::CodexOfficialAuthConfig {
                mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
                account_id: Some(account),
            });
        let entry =
            json!({"model":"visible-alias", "upstreamModel":"wire", "maxContextWindow":2000000});
        let summary = model_capability_summary(&provider, &entry, &[]);
        assert_eq!(summary.context_window, Some(272000));
        assert_eq!(summary.context_window_source, "account_directory");
        let capped = model_capability_summary(
            &provider,
            &json!({"model":"visible-alias", "upstreamModel":"wire", "maxContextWindow":128000}),
            &[],
        );
        assert_eq!(capped.context_window, Some(128000));
        provider.settings_config["model_context_window"] = json!("64000");
        let provider_summary = model_capability_summary(&provider, &entry, &[]);
        assert_eq!(provider_summary.context_window, Some(64000));
        assert_eq!(provider_summary.context_window_source, "provider");
        let explicit = model_capability_summary(
            &provider,
            &json!({"model":"visible-alias", "upstreamModel":"wire", "contextWindow":"1000000"}),
            &[],
        );
        assert_eq!(explicit.context_window, Some(1000000));
        assert_eq!(explicit.context_window_source, "provider_model");
        assert!(provider.settings_config["modelCatalog"]["models"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    fn route(
        id: &str,
        target_provider_id: &str,
        model_selection: CodexModelSelection,
    ) -> CodexRoutingRouteV2 {
        CodexRoutingRouteV2 {
            id: id.to_string(),
            label: Some(id.to_string()),
            enabled: true,
            target_provider_id: target_provider_id.to_string(),
            model_selection,
            match_prefixes: Vec::new(),
            aliases: BTreeMap::new(),
            auth_policy: CodexRouteAuthPolicy::default(),
        }
    }

    fn plan(routes: Vec<CodexRoutingRouteV2>) -> CodexRoutingConfigV2 {
        CodexRoutingConfigV2 {
            schema_version: 2,
            enabled: true,
            default_route_id: routes.first().map(|route| route.id.clone()),
            routes,
            subagent_version: None,
            subagent_v2: None,
            spawn_agent_models: Vec::new(),
            extensions: BTreeMap::new(),
        }
    }

    fn compile(
        plan: &CodexRoutingConfigV2,
        providers: impl IntoIterator<Item = Provider>,
    ) -> CompiledCodexRoutingPlan {
        let providers = providers
            .into_iter()
            .map(|provider| (provider.id.clone(), provider))
            .collect::<HashMap<_, _>>();
        compile_v2(plan, &providers).expect("compile v2")
    }

    #[test]
    #[serial_test::serial]
    fn cold_compile_indexes_catalog_once_for_shared_routes() {
        use crate::codex_multirouter::catalog::take_catalog_row_visits;

        for row_count in [12, 256] {
            let models = (0..row_count)
                .map(|index| json!({"model": format!("public-{index}"), "upstreamModel": format!("wire-{index}")}))
                .collect::<Vec<_>>();
            let source = provider("source", "Source", "openai_chat", json!(models));
            let mut first = route("first", "source", CodexModelSelection::All);
            first.aliases.insert("first-a".into(), "wire-0".into());
            first.aliases.insert("first-b".into(), "public-0".into());
            let second = route(
                "second",
                "source",
                CodexModelSelection::Include {
                    models: (0..row_count)
                        .map(|index| format!("wire-{index}"))
                        .collect(),
                },
            );

            take_catalog_row_visits();
            ROUTE_AUTH_RESOLUTIONS.with(|count| count.set(0));
            MODEL_CAPABILITY_RESOLUTIONS.with(|count| count.set(0));
            let compiled = compile(&plan(vec![first, second]), [source]);
            assert_eq!(take_catalog_row_visits(), row_count);
            assert_eq!(ROUTE_AUTH_RESOLUTIONS.with(std::cell::Cell::get), 2);
            assert_eq!(
                MODEL_CAPABILITY_RESOLUTIONS.with(std::cell::Cell::get),
                2 * row_count
            );
            assert_eq!(compiled.model_catalog.len(), 2 * row_count + 1);
            let model = |alias: &str| {
                compiled
                    .model_catalog
                    .iter()
                    .find(|model| model.visible_model == alias)
                    .unwrap()
            };
            assert_eq!(model("first-a").upstream_model, "wire-0");
            assert_eq!(
                model("first-a").capability_summary,
                model("first-b").capability_summary
            );
        }
    }

    #[test]
    fn router_duplicate_public_models_fail_closed_independent_of_row_order_or_exclusions() {
        for reverse in [false, true] {
            for second_excluded in [false, true] {
                for selection in [
                    CodexModelSelection::All,
                    CodexModelSelection::Include {
                        models: vec!["shared".into()],
                    },
                ] {
                    let mut models = vec![
                        json!({"model": "Shared", "upstreamModel": "wire-first"}),
                        json!({
                            "model": "shared", "upstreamModel": "wire-second",
                            "enabled": !second_excluded
                        }),
                        json!({"model": "safe"}),
                    ];
                    if reverse {
                        models.reverse();
                    }
                    let source = provider("source", "Source", "openai_chat", json!(models));
                    let providers = HashMap::from([(source.id.clone(), source)]);
                    let routing = plan(vec![route("source-route", "source", selection)]);
                    let error = compile_v2(&routing, &providers)
                        .err()
                        .expect("ambiguous canonical public IDs must not choose a wire model");
                    assert_eq!(error.code, "catalog_model_ambiguous");
                }
            }
        }
    }

    #[test]
    fn router_duplicate_public_models_do_not_block_an_unrelated_closed_selection() {
        let source = provider(
            "source",
            "Source",
            "openai_chat",
            json!([
                {"model": "Shared", "upstreamModel": "wire-first"},
                {"model": "shared", "upstreamModel": "wire-second", "enabled": false},
                {"model": "safe"}
            ]),
        );
        let routing = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::Include {
                models: vec!["safe".into()],
            },
        )]);
        assert_eq!(compile(&routing, [source]).visible_models, vec!["safe"]);
    }

    #[test]
    fn include_identity_exact_public_model_outranks_a_sibling_upstream_id() {
        for reverse in [false, true] {
            let mut models = vec![
                json!({"model": "public", "upstreamModel": "wire-a", "contextWindow": 64000}),
                json!({"model": "sibling", "upstreamModel": "public", "contextWindow": 128000}),
            ];
            if reverse {
                models.reverse();
            }
            let source = provider("source", "Source", "openai_responses", json!(models));
            let providers = HashMap::from([(source.id.clone(), source)]);
            let routing = plan(vec![route(
                "source-route",
                "source",
                CodexModelSelection::Include {
                    models: vec![" PUBLIC ".into()],
                },
            )]);
            let compiled = compile_v2_strict(&routing, &providers)
                .expect("an exact public selection must have one canonical owner");
            assert_eq!(compiled.visible_models, vec!["public"], "reverse={reverse}");
            assert_eq!(compiled.routes[0].visible_models, vec!["public"]);
            assert_eq!(compiled.spawn_agent_models, vec!["public"]);
            assert_eq!(compiled.model_catalog[0].upstream_model, "wire-a");
            assert_eq!(
                compiled.model_catalog[0].capability_summary.context_window,
                Some(64000)
            );
        }
    }

    #[test]
    fn include_identity_disabled_public_model_cannot_select_a_sibling_upstream_id() {
        for reverse in [false, true] {
            let mut models = vec![
                json!({"model": "public", "upstreamModel": "wire-a", "enabled": false}),
                json!({"model": "sibling", "upstreamModel": "public"}),
            ];
            if reverse {
                models.reverse();
            }
            let source = provider("source", "Source", "openai_responses", json!(models));
            let providers = HashMap::from([(source.id.clone(), source)]);
            let routing = plan(vec![route(
                "source-route",
                "source",
                CodexModelSelection::Include {
                    models: vec!["public".into()],
                },
            )]);
            let compiled = compile_v2(&routing, &providers)
                .expect("fact updates retain an unavailable closed selection");
            assert!(compiled.visible_models.is_empty(), "reverse={reverse}");
            assert!(compiled.routes[0].visible_models.is_empty());
            assert!(compiled.spawn_agent_models.is_empty());
            assert!(compiled.model_catalog.is_empty());
            assert!(compiled.warnings.iter().any(|warning| {
                warning.code == "selected_model_unavailable"
                    && warning.route_id.as_deref() == Some("source-route")
                    && warning.message.contains("public")
            }));
            assert_eq!(
                compile_v2_strict(&routing, &providers).unwrap_err().code,
                "selected_model_missing"
            );
        }
    }

    #[test]
    fn include_identity_ambiguous_upstream_reference_fails_closed() {
        for reverse in [false, true] {
            for second_disabled in [false, true] {
                let mut models = vec![
                    json!({"model": "first", "upstreamModel": "shared-wire"}),
                    json!({
                        "model": "second", "upstreamModel": "shared-wire",
                        "enabled": !second_disabled
                    }),
                ];
                if reverse {
                    models.reverse();
                }
                let source = provider("source", "Source", "openai_responses", json!(models));
                let providers = HashMap::from([(source.id.clone(), source)]);
                let routing = plan(vec![route(
                    "source-route",
                    "source",
                    CodexModelSelection::Include {
                        models: vec!["shared-wire".into()],
                    },
                )]);
                let error = compile_v2(&routing, &providers)
                    .expect_err("an ambiguous upstream reference cannot expand a closed selection");
                assert_eq!(
                    error.code, "catalog_model_ambiguous",
                    "reverse={reverse}, second_disabled={second_disabled}"
                );
            }
        }
    }

    #[test]
    fn include_identity_unique_upstream_reference_retains_its_canonical_row() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([
                {"model": "public", "upstreamModel": "wire-a"},
                {"model": "other", "upstreamModel": "wire-b"}
            ]),
        );
        let providers = HashMap::from([(source.id.clone(), source)]);
        let routing = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::Include {
                models: vec![" WIRE-A ".into()],
            },
        )]);
        let compiled = compile_v2_strict(&routing, &providers)
            .expect("a unique upstream binding remains supported");
        assert_eq!(compiled.visible_models, vec!["public"]);
        assert_eq!(compiled.model_catalog[0].canonical_model, "public");
        assert_eq!(compiled.model_catalog[0].upstream_model, "wire-a");
        assert!(compiled.warnings.is_empty());
    }

    #[test]
    fn router_duplicate_wire_models_keep_distinct_public_rows_and_provider_owners() {
        let alpha = provider(
            "alpha",
            "Alpha",
            "openai_chat",
            json!([
                {"model": "first", "upstreamModel": "shared-wire"},
                {"model": "second", "upstreamModel": "shared-wire"}
            ]),
        );
        let beta = provider(
            "beta",
            "Beta",
            "openai_chat",
            json!([{"model": "first", "upstreamModel": "shared-wire"}]),
        );
        let routing = plan(vec![
            route("alpha-route", "alpha", CodexModelSelection::All),
            route("beta-route", "beta", CodexModelSelection::All),
        ]);
        let compiled = compile(&routing, [alpha, beta]);
        assert_eq!(
            compiled.visible_models,
            vec!["first-alpha", "second", "first-beta"]
        );
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .map(|model| (
                    model.target_provider_id.as_str(),
                    model.upstream_model.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("alpha", "shared-wire"),
                ("alpha", "shared-wire"),
                ("beta", "shared-wire")
            ]
        );
    }

    #[test]
    fn provider_default_protocol_is_inherited_without_route_snapshot() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}]),
        );
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );

        assert_eq!(compiled.model_catalog[0].api_format, "openai_responses");
        assert_eq!(compiled.model_catalog[0].api_format_source, "provider");
    }

    #[test]
    fn compiler_normalizes_legacy_catalog_aliases_before_validation() {
        let provider = provider(
            "legacy",
            "Legacy",
            "openai_responses",
            json!([{
                "model": "legacy-visible",
                "upstream_model": "legacy-upstream",
                "context_window": "128K"
            }]),
        );
        let compiled = compile(
            &plan(vec![route(
                "router-legacy",
                "legacy",
                CodexModelSelection::All,
            )]),
            [provider],
        );

        assert_eq!(compiled.visible_models, vec!["legacy-visible"]);
        assert_eq!(compiled.model_catalog[0].upstream_model, "legacy-upstream");
        assert_eq!(
            compiled.model_catalog[0].capability_summary.context_window,
            Some(128_000)
        );
    }

    #[test]
    fn spawn_agent_selection_is_filtered_by_compiled_visible_models() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}, {"model": "qwen3.9"}]),
        );
        let mut plan = plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]);
        plan.spawn_agent_models = vec!["qwen3.9".to_string(), "removed".to_string()];
        let compiled = compile(&plan, [provider]);

        assert_eq!(compiled.spawn_agent_models, vec!["qwen3.9", "qwen3.8"]);
    }

    #[test]
    fn disabled_provider_models_are_excluded_from_v2_routes_and_spawn_agents() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([
                {"model": "qwen-enabled"},
                {"model": "qwen-disabled", "enabled": false}
            ]),
        );
        let mut plan = plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]);
        plan.spawn_agent_models = vec!["qwen-disabled".to_string(), "qwen-enabled".to_string()];

        let compiled = compile(&plan, [provider]);

        assert_eq!(compiled.visible_models, vec!["qwen-enabled"]);
        assert_eq!(compiled.routes[0].visible_models, vec!["qwen-enabled"]);
        assert_eq!(compiled.spawn_agent_models, vec!["qwen-enabled"]);
    }

    #[test]
    fn missing_target_catalog_is_not_compiled_as_an_empty_projection() {
        let mut provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}]),
        );
        provider
            .settings_config
            .as_object_mut()
            .expect("provider settings object")
            .remove("modelCatalog");

        let providers = [(provider.id.clone(), provider)].into_iter().collect();
        let error = compile_v2(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            &providers,
        )
        .expect_err("missing catalog must not compile as empty");

        assert_eq!(error.code, "target_provider_catalog_unavailable");
    }

    #[test]
    fn authoritative_empty_target_catalog_compiles_to_empty_projection() {
        let provider = provider("qwen", "Qwen", "openai_responses", json!([]));
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );

        assert!(compiled.visible_models.is_empty());
        assert!(compiled.model_catalog.is_empty());
    }

    #[test]
    fn follow_all_uses_current_canonical_catalog_after_removal_or_emptying() {
        for models in [
            json!([{"model": "kept"}, {"model": "excluded", "enabled": false}]),
            json!([]),
        ] {
            let mut source = provider("qwen", "Qwen", "openai_responses", models.clone());
            source.settings_config["model_catalog"] = json!({
                "models": [{"model": "removed"}, {"model": "excluded"}]
            });
            let mut plan = plan(vec![route("all", "qwen", CodexModelSelection::All)]);
            plan.spawn_agent_models = vec![
                "removed".to_string(),
                "excluded".to_string(),
                "kept".to_string(),
            ];
            let compiled = compile(&plan, [source]);
            let expected = if models.as_array().unwrap().is_empty() {
                Vec::<String>::new()
            } else {
                vec!["kept".to_string()]
            };
            assert_eq!(compiled.visible_models, expected);
            assert_eq!(compiled.routes[0].visible_models, expected);
            assert_eq!(compiled.spawn_agent_models, expected);
        }
    }

    #[test]
    fn unavailable_include_models_do_not_block_provider_fact_updates() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.9"}]),
        );
        let route = route(
            "router-qwen",
            "qwen",
            CodexModelSelection::Include {
                models: vec!["qwen3.8".to_string(), "qwen3.9".to_string()],
            },
        );

        let compiled = compile(&plan(vec![route]), [provider]);

        assert_eq!(compiled.visible_models, vec!["qwen3.9"]);
        assert!(compiled.warnings.iter().any(|warning| {
            warning.code == "selected_model_unavailable"
                && warning.route_id.as_deref() == Some("router-qwen")
                && warning.message.contains("qwen3.8")
        }));
    }

    #[test]
    fn disabled_routes_do_not_require_stale_provider_dependencies() {
        let mut disabled = route(
            "disabled-qwen",
            "deleted-provider",
            CodexModelSelection::Include {
                models: vec!["deleted-model".to_string()],
            },
        );
        disabled.enabled = false;

        let compiled = compile_v2(&plan(vec![disabled]), &HashMap::new())
            .expect("disabled route must not block the active plan");

        assert!(compiled.visible_models.is_empty());
        assert!(compiled.warnings.is_empty());
    }

    #[test]
    fn model_protocol_overrides_provider_default_per_canonical_model() {
        let provider = provider(
            "mixed",
            "Mixed",
            "openai_chat",
            json!([
                {"model": "chat-model"},
                {"model": "responses-model", "apiFormat": "openai_responses"}
            ]),
        );
        let compiled = compile(
            &plan(vec![route(
                "router-mixed",
                "mixed",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let formats = compiled
            .model_catalog
            .iter()
            .map(|model| {
                (
                    model.canonical_model.as_str(),
                    model.api_format.as_str(),
                    model.api_format_source.as_str(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            formats,
            vec![
                ("chat-model", "openai_chat", "provider"),
                ("responses-model", "openai_responses", "provider_model"),
            ]
        );
    }

    #[test]
    fn all_auto_includes_new_models_while_include_remains_closed() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen-a"}, {"model": "qwen-b"}]),
        );
        let all = compile(
            &plan(vec![route("all", "qwen", CodexModelSelection::All)]),
            [provider.clone()],
        );
        let included = compile(
            &plan(vec![route(
                "include",
                "qwen",
                CodexModelSelection::Include {
                    models: vec!["qwen-a".to_string()],
                },
            )]),
            [provider],
        );

        assert_eq!(all.visible_models, vec!["qwen-a", "qwen-b"]);
        assert_eq!(included.visible_models, vec!["qwen-a"]);
    }

    #[test]
    fn follow_all_keeps_new_included_source_rows_beyond_persisted_route_aliases() {
        let aliases = [
            ("gpt-5.6-luna-sublyx", "gpt-5.6-luna"),
            ("gpt-5.6-sol-sublyx", "gpt-5.6-sol"),
            ("gpt-5.6-terra-sublyx", "gpt-5.6-terra"),
            ("gpt-6-astra-sublyx", "gpt-6-astra"),
            ("gpt-6-luna-sublyx", "gpt-6-luna"),
            ("gpt-6-sol-sublyx", "gpt-6-sol"),
            ("gpt-6.1-sol-sublyx", "gpt-6.1-sol"),
        ];
        let mut rows = aliases
            .iter()
            .map(|(visible, upstream)| {
                json!({"model": visible, "upstreamModel": upstream, "enabled": true})
            })
            .collect::<Vec<_>>();
        let newly_included = ["gpt-6", "gpt-5.6", "gpt-6.1-terra"];
        rows.extend(
            newly_included
                .iter()
                .map(|model| json!({"model": model, "enabled": false})),
        );
        rows.push(json!({"model": "gpt-excluded", "enabled": false}));
        let mut source = provider("sublyx", "Sublyx", "openai_responses", json!(rows));
        let mut source_route = route("router-sublyx", &source.id, CodexModelSelection::All);
        source_route.match_prefixes = vec!["gpt".to_string()];
        source_route.aliases = aliases
            .iter()
            .map(|(visible, upstream)| (visible.to_string(), upstream.to_string()))
            .collect();
        let routing = plan(vec![source_route]);
        let before = compile(&routing, [source.clone()]);
        let mut expected = aliases
            .iter()
            .map(|(visible, _)| visible.to_string())
            .collect::<Vec<_>>();
        assert_eq!(before.visible_models, expected);

        // The route's persisted aliases are presentation mappings, not a saved
        // include list. Keeping them unchanged must not freeze an All route at
        // the previous seven-model projection when the source includes more.
        for row in source.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .unwrap()
        {
            if newly_included.contains(&row["model"].as_str().unwrap()) {
                row["enabled"] = json!(true);
            }
        }
        let after = compile(&routing, [source]);
        expected.extend(newly_included.iter().map(|model| model.to_string()));
        assert_eq!(after.visible_models, expected);
        assert_eq!(after.routes[0].visible_models, expected);
        assert_eq!(after.model_catalog.len(), 10);
        assert_ne!(before.dependency_fingerprint, after.dependency_fingerprint);
        assert!(after.warnings.is_empty());
        for model in newly_included {
            let compiled = after
                .model_catalog
                .iter()
                .find(|candidate| candidate.visible_model == model)
                .expect("newly included source model must be projected");
            assert_eq!(compiled.canonical_model, model);
            assert_eq!(compiled.upstream_model, model);
        }
    }

    #[test]
    fn explicit_aliases_are_preserved_and_collisions_get_stable_provider_aliases() {
        let official = provider(
            "codex-official",
            "OpenAI Official",
            "openai_responses",
            json!([{"model": "shared-model"}]),
        );
        let relay = provider(
            "relay",
            "Qwen Relay",
            "openai_responses",
            json!([{"model": "shared-model"}]),
        );
        let mut relay_route = route("relay-route", "relay", CodexModelSelection::All);
        relay_route
            .aliases
            .insert("my-qwen".to_string(), "shared-model".to_string());
        let compiled = compile(
            &plan(vec![
                route("official-route", "codex-official", CodexModelSelection::All),
                relay_route,
            ]),
            [relay, official],
        );
        let visible = compiled
            .model_catalog
            .iter()
            .map(|model| {
                (
                    model.target_provider_id.as_str(),
                    model.visible_model.as_str(),
                    model.canonical_model.as_str(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            visible,
            vec![
                ("codex-official", "shared-model", "shared-model"),
                ("relay", "my-qwen", "shared-model"),
            ]
        );
    }

    fn grouped_alias_source() -> Provider {
        provider(
            "grouped-source",
            "Grouped Source",
            "openai_responses",
            json!([
                {"model":"wire--ccg-a", "upstreamModel":"wire",
                 "apiKeyGroupId":"a", "apiKeyGroupGenerated":true,
                 "contextWindow":64000, "reasoning":{"supportedEfforts":["low"],"defaultEffort":"low"}},
                {"model":"wire--ccg-b", "upstreamModel":"wire",
                 "apiKeyGroupId":"b", "apiKeyGroupGenerated":true,
                 "contextWindow":128000, "reasoning":{"supportedEfforts":["high"],"defaultEffort":"high"}}
            ]),
        )
    }

    #[test]
    fn saved_group_alias_does_not_rebind_when_public_name_appears() {
        let group = "wire--codex-key-sublyx-first";
        for group_state in ["enabled", "excluded", "removed"] {
            let mut rows = vec![json!({"model":"Shared", "upstreamModel":"other-wire"})];
            if group_state != "removed" {
                rows.push(json!({
                    "model": group,
                    "upstreamModel": "wire",
                    "apiKeyGroupId": "first",
                    "enabled": group_state == "enabled",
                }));
            }
            let source = provider("sublyx", "Sublyx", "openai_responses", json!(rows));
            let mut source_route = route("sublyx-route", &source.id, CodexModelSelection::All);
            source_route.aliases.insert("shared".into(), group.into());
            let routing = plan(vec![source_route]);
            let providers = HashMap::from([(source.id.clone(), source)]);
            let compiled = compile_v2(&routing, &providers).expect("keep the other eligible rows");
            let names = compiled
                .model_catalog
                .iter()
                .map(|row| (row.visible_model.as_str(), row.canonical_model.as_str()))
                .collect::<Vec<_>>();
            let mut expected = vec![("Shared-sublyx", "Shared")];
            if group_state == "enabled" {
                expected.push(("shared", group));
                assert!(compile_v2_strict(&routing, &providers).is_ok());
            } else {
                assert_eq!(
                    compile_v2_strict(&routing, &providers).unwrap_err().code,
                    "alias_target_missing"
                );
            }
            assert_eq!(names, expected, "{group_state}");
        }
    }

    #[test]
    fn shared_wire_aliases_preserve_each_exact_public_source_row() {
        for selection in [
            CodexModelSelection::All,
            CodexModelSelection::Include {
                models: vec!["wire--ccg-a".into(), "wire--ccg-b".into()],
            },
        ] {
            let source = grouped_alias_source();
            let mut source_route = route("grouped-route", &source.id, selection);
            source_route.aliases = BTreeMap::from([
                ("wire--ccg-a".into(), "wire".into()),
                ("wire--ccg-b".into(), "wire".into()),
            ]);
            let routing = plan(vec![source_route]);
            let providers = HashMap::from([(source.id.clone(), source.clone())]);
            let compiled =
                compile_v2_strict(&routing, &providers).expect("exact public owners remain valid");
            assert_eq!(compiled.visible_models, vec!["wire--ccg-a", "wire--ccg-b"]);
            assert_eq!(compiled.model_catalog.len(), 2);
            for (index, group, context, effort) in
                [(0, "a", 64000, "low"), (1, "b", 128000, "high")]
            {
                let model = &compiled.model_catalog[index];
                assert_eq!(model.canonical_model, format!("wire--ccg-{group}"));
                assert_eq!(model.visible_model, model.canonical_model);
                assert_eq!(model.upstream_model, "wire");
                assert_eq!(model.capability_summary.context_window, Some(context));
                assert_eq!(
                    model.capability_summary.reasoning.as_ref().unwrap()["supportedEfforts"],
                    json!([effort])
                );
                let row = catalog_models(&source.settings_config)
                    .unwrap()
                    .iter()
                    .find(|row| row["model"].as_str() == Some(&model.canonical_model))
                    .unwrap();
                assert_eq!(row["apiKeyGroupId"], group);
            }
            assert!(compiled.warnings.is_empty());
        }
    }

    #[test]
    fn shared_wire_alias_without_exact_public_owner_fails_closed() {
        let source = grouped_alias_source();
        let mut source_route = route("grouped-route", &source.id, CodexModelSelection::All);
        source_route
            .aliases
            .insert("new-visible".into(), "wire".into());
        let routing = plan(vec![source_route]);
        let providers = HashMap::from([(source.id.clone(), source)]);
        for compiled in [
            compile_v2(&routing, &providers),
            compile_v2_strict(&routing, &providers),
        ] {
            let error = compiled
                .expect_err("ambiguous upstream target must not clone the first source row");
            assert_eq!(error.code, "alias_target_ambiguous");
        }
    }

    #[test]
    fn shared_wire_alias_cannot_retarget_an_unavailable_exact_public_row() {
        for disabled in [false, true] {
            let mut source = grouped_alias_source();
            let selection = if disabled {
                source.settings_config["modelCatalog"]["models"][0]["enabled"] = json!(false);
                CodexModelSelection::All
            } else {
                CodexModelSelection::Include {
                    models: vec!["wire--ccg-b".into()],
                }
            };
            let mut source_route = route("grouped-route", &source.id, selection);
            source_route.aliases = BTreeMap::from([
                ("wire--ccg-a".into(), "wire".into()),
                ("wire--ccg-b".into(), "wire".into()),
            ]);
            let routing = plan(vec![source_route]);
            let providers = HashMap::from([(source.id.clone(), source)]);
            let compiled =
                compile_v2(&routing, &providers).expect("non-strict updates retain available rows");
            assert_eq!(
                compiled.visible_models,
                vec!["wire--ccg-b"],
                "disabled={disabled}"
            );
            assert_eq!(compiled.model_catalog[0].canonical_model, "wire--ccg-b");
            assert!(compiled
                .warnings
                .iter()
                .any(|warning| warning.code == "alias_target_unavailable"));
            assert_eq!(
                compile_v2_strict(&routing, &providers).unwrap_err().code,
                "alias_target_missing"
            );
        }
    }

    #[test]
    fn shared_wire_alias_exact_public_target_outranks_sibling_wire_identity() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([
                {"model":"shared-wire", "upstreamModel":"wire-a", "contextWindow":64000},
                {"model":"second", "upstreamModel":"shared-wire", "contextWindow":128000}
            ]),
        );
        let mut source_route = route("source-route", &source.id, CodexModelSelection::All);
        source_route
            .aliases
            .insert("new-visible".into(), "shared-wire".into());
        let compiled = compile(&plan(vec![source_route]), [source]);
        assert_eq!(compiled.visible_models, vec!["new-visible", "second"]);
        let renamed = &compiled.model_catalog[0];
        assert_eq!(renamed.canonical_model, "shared-wire");
        assert_eq!(renamed.upstream_model, "wire-a");
        assert_eq!(renamed.capability_summary.context_window, Some(64000));
    }

    #[test]
    fn aliases_accept_upstream_model_ids_from_provider_catalog() {
        let relay = provider(
            "5626e6b9-33cb-4c3b-8d16-af8176e16209",
            "DeepSeek Relay",
            "openai_responses",
            json!([{
                "model": "deepseek-v4-flash",
                "upstreamModel": "deepseek-v4-flash-0731"
            }]),
        );
        let mut relay_route = route(
            "router-5626e6b9-33cb-4c3b-8d16-af8176e16209",
            &relay.id,
            CodexModelSelection::All,
        );
        relay_route.aliases.insert(
            "deepseek-v4-flash-0731".to_string(),
            "deepseek-v4-flash-0731".to_string(),
        );

        let compiled = compile(&plan(vec![relay_route]), [relay]);

        assert_eq!(
            compiled.model_catalog[0].visible_model,
            "deepseek-v4-flash-0731"
        );
        assert_eq!(
            compiled.model_catalog[0].canonical_model,
            "deepseek-v4-flash"
        );
        assert_eq!(
            compiled.model_catalog[0].upstream_model,
            "deepseek-v4-flash-0731"
        );
    }

    #[test]
    fn include_selection_accepts_alias_target_upstream_model_id() {
        let relay = provider(
            "5626e6b9-33cb-4c3b-8d16-af8176e16209",
            "DeepSeek Relay",
            "openai_responses",
            json!([{
                "model": "deepseek-v4-flash",
                "upstreamModel": "deepseek-v4-flash-0731"
            }]),
        );
        let mut relay_route = route(
            "router-5626e6b9-33cb-4c3b-8d16-af8176e16209",
            &relay.id,
            CodexModelSelection::Include {
                models: vec!["deepseek-v4-flash".to_string()],
            },
        );
        relay_route.aliases.insert(
            "deepseek-v4-flash-0731".to_string(),
            "deepseek-v4-flash-0731".to_string(),
        );

        let compiled = compile(&plan(vec![relay_route]), [relay]);

        assert_eq!(compiled.visible_models, vec!["deepseek-v4-flash-0731"]);
        assert_eq!(
            compiled.model_catalog[0].canonical_model,
            "deepseek-v4-flash"
        );
        assert_eq!(
            compiled.model_catalog[0].upstream_model,
            "deepseek-v4-flash-0731"
        );
    }

    #[test]
    fn persisted_alias_does_not_follow_provider_rename() {
        let relay = provider(
            "relay",
            "Renamed Relay",
            "openai_responses",
            json!([{"model": "shared-model"}]),
        );
        let mut relay_route = route("relay-route", "relay", CodexModelSelection::All);
        relay_route
            .aliases
            .insert("shared-model-relay".to_string(), "shared-model".to_string());

        let compiled = compile(&plan(vec![relay_route]), [relay]);

        assert_eq!(compiled.visible_models, vec!["shared-model-relay"]);
        assert_eq!(compiled.model_catalog[0].canonical_model, "shared-model");
    }

    #[test]
    fn capability_summary_comes_from_the_canonical_model_entry() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{
                "model": "qwen3.8",
                "contextWindow": 262144,
                "inputModalities": ["text", "image"],
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "high"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"}
                },
                "codexCache": {
                    "cacheMode": "auto_prefix_cache",
                    "supportsPromptCacheKey": false,
                    "usageFields": ["usage.cached_tokens"]
                },
                "supportsParallelToolCalls": true,
                "baseInstructions": "Use the Provider model contract.",
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]),
        );
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.context_window, Some(262_144));
        assert_eq!(summary.input_modalities, vec!["text", "image"]);
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("controlKind")),
            Some(&json!("graded"))
        );
        assert_eq!(
            summary
                .codex_cache
                .as_ref()
                .and_then(|value| value.get("cacheMode")),
            Some(&json!("auto_prefix_cache"))
        );
        assert_eq!(summary.context_window_source, "provider_model");
        assert_eq!(summary.input_modalities_source, "provider_model");
        assert_eq!(summary.reasoning_source, "provider_model");
        assert_eq!(summary.codex_cache_source, "provider_model");
        assert_eq!(summary.supports_parallel_tool_calls, Some(true));
        assert_eq!(
            summary.base_instructions.as_deref(),
            Some("Use the Provider model contract.")
        );
        assert_eq!(
            summary
                .codex_ultra
                .as_ref()
                .and_then(|value| value.get("providerEffort")),
            Some(&json!("high"))
        );
    }

    #[test]
    fn identical_gpt_ids_keep_sublyx_and_openrouter_contracts_isolated_end_to_end() {
        use crate::codex_multirouter::projection::effective_settings_for_candidate_with_providers;
        use crate::proxy::providers::{
            prepare_codex_native_responses_model, resolve_codex_chat_reasoning_config,
            resolve_codex_v2_routed_provider,
            transform_codex_chat::responses_to_chat_completions_with_reasoning,
        };
        use crate::reasoning_capabilities::{
            provider_metadata::openrouter_reasoning_capability_from_model_entry,
            reasoning_evidence_scope_for_settings, resolve_codex_model_capability_with_library,
        };

        // Deliberately use the same ID, including the suffix, at both gateways.
        // Only provider identity may select Sublyx's contract; OpenRouter's
        // explicit API metadata must retain its native max tier.
        let model_id = "gpt-6.1-sol-sublyx";
        let openrouter_reasoning = openrouter_reasoning_capability_from_model_entry(&json!({
            "id": model_id,
            "supported_parameters": ["reasoning"],
            "reasoning": {
                "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
                "default_effort": "medium",
                "mandatory": true
            }
        }))
        .expect("OpenRouter API metadata is a valid graded contract");
        let mut openrouter = provider(
            "gateway-b",
            "OpenRouter",
            "openai_chat",
            json!([{
                "model": model_id,
                "reasoning": openrouter_reasoning,
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]),
        );
        // API-derived automatic evidence is trusted only for the endpoint and
        // wire model that produced it. Exercise the production provenance
        // boundary rather than treating this persisted detection as a user edit.
        let scope = reasoning_evidence_scope_for_settings(&openrouter.settings_config, model_id)
            .expect("OpenRouter fixture has a valid current endpoint and wire model");
        openrouter.settings_config["modelCatalog"]["models"][0]["reasoning"]["evidenceScope"] =
            serde_json::to_value(scope).expect("serialize current API evidence scope");
        let sublyx = provider(
            "gateway-a",
            "Sublyx",
            "openai_responses",
            json!([{"model": model_id}]),
        );
        let providers = [sublyx.clone(), openrouter.clone()]
            .into_iter()
            .map(|provider| (provider.id.clone(), provider))
            .collect::<HashMap<_, _>>();
        let source_settings = providers
            .iter()
            .map(|(id, provider)| (id.clone(), provider.settings_config.clone()))
            .collect::<HashMap<_, _>>();

        // Route order must not change either model's capability or leak one
        // provider's normalization into the other's persisted inventory.
        for order in [["gateway-a", "gateway-b"], ["gateway-b", "gateway-a"]] {
            let routing = plan(
                order
                    .iter()
                    .enumerate()
                    .map(|(index, id)| {
                        let mut route =
                            route(&format!("route-{index}"), id, CodexModelSelection::All);
                        // Presentation labels are deliberately misleading and
                        // must never replace the actual target's identity.
                        route.label = Some(if *id == "gateway-a" {
                            "OpenRouter display label".into()
                        } else {
                            "Sublyx display label".into()
                        });
                        route
                    })
                    .collect(),
            );
            let compiled = compile_v2(&routing, &providers).expect("compile isolated routes");
            let router = Provider::with_id(
                "router".into(),
                "Router".into(),
                json!({"codexRouting": routing}),
                None,
            );
            let projected =
                effective_settings_for_candidate_with_providers(&router, true, &providers)
                    .expect("project both provider-owned contracts");
            let projected_models = catalog_models(&projected).expect("canonical picker catalog");
            assert_eq!(compiled.model_catalog.len(), 2);
            assert_eq!(projected_models.len(), 2);

            for (provider_id, native_efforts, selectable_efforts) in [
                (
                    "gateway-a",
                    vec!["low", "medium", "high", "xhigh", "max"],
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gateway-b",
                    vec!["low", "medium", "high", "xhigh", "max"],
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
            ] {
                let target = &providers[provider_id];
                let compiled_model = compiled
                    .model_catalog
                    .iter()
                    .find(|entry| entry.target_provider_id == provider_id)
                    .expect("provider appears once in the routed catalog");
                let projected_model = projected_models
                    .iter()
                    .find(|entry| entry["model"] == compiled_model.visible_model)
                    .expect("compiled model appears in picker projection");
                let request_resolution =
                    resolve_codex_model_capability_with_library(target, model_id, None, None);
                let request_capability = request_resolution
                    .capability
                    .expect("request resolver has a provider-scoped contract");
                let projected_capability: CodexModelReasoningCapability =
                    serde_json::from_value(projected_model["reasoning"].clone())
                        .expect("picker projection contains a valid capability");
                assert_eq!(projected_capability, request_capability);
                let routed = resolve_codex_v2_routed_provider(
                    &router,
                    &json!({"model": compiled_model.visible_model}),
                    &providers,
                )
                .expect("resolve the current target provider")
                .expect("visible model has a route")
                .into_effective_provider();
                assert_eq!(
                    resolve_codex_model_capability_with_library(&routed, model_id, None, None)
                        .capability,
                    Some(request_capability.clone()),
                    "route labels must not change the target provider's capability"
                );
                assert_eq!(
                    compiled_model.capability_summary.reasoning,
                    Some(serde_json::to_value(&request_capability).unwrap())
                );
                assert_eq!(request_capability.supported_efforts, native_efforts);
                assert_eq!(request_capability.upstream.format, "reasoning_object");
                assert_eq!(request_capability.upstream.parameter, "reasoning.effort");
                let selectable = resolve_subagent_reasoning_capability(Some(&projected_capability));
                assert_eq!(
                    selectable
                        .codex_selectable_efforts
                        .iter()
                        .map(|effort| effort.as_str())
                        .collect::<Vec<_>>(),
                    selectable_efforts
                );
                if provider_id == "gateway-a" {
                    let mut default_request = json!({"model": model_id, "input": "test"});
                    prepare_codex_native_responses_model(&routed, &mut default_request)
                        .expect("Sublyx uses the projected default for omitted effort");
                    assert_eq!(default_request["reasoning"]["effort"], "medium");
                    assert_eq!(
                        request_capability.upstream.effort_map.get("max"),
                        Some(&"max".to_string())
                    );
                    assert_eq!(
                        selectable.effort_map.get(&CodexReasoningEffort::Ultra),
                        Some(&CodexReasoningEffort::Max)
                    );
                    let mut request = json!({
                        "model": model_id,
                        "input": "test",
                        "reasoning": {"effort": "ultra"}
                    });
                    prepare_codex_native_responses_model(&routed, &mut request)
                        .expect("Sublyx Ultra maps on the native Responses boundary");
                    // Native-Max Sublyx rows use the native max tier for Ultra.
                    assert_eq!(request["reasoning"]["effort"], "max");
                    let mut max_request = json!({
                        "model": model_id,
                        "input": "test",
                        "reasoning": {"effort": "max"}
                    });
                    prepare_codex_native_responses_model(&routed, &mut max_request)
                        .expect("Sublyx native max remains a supported effort");
                    assert_eq!(max_request["reasoning"]["effort"], "max");
                } else {
                    assert_eq!(
                        selectable.effort_map.get(&CodexReasoningEffort::Max),
                        Some(&CodexReasoningEffort::Max)
                    );
                    let request = json!({
                        "model": model_id,
                        "input": "test",
                        "reasoning": {"effort": "max"}
                    });
                    assert_eq!(
                        selectable.effort_map.get(&CodexReasoningEffort::Ultra),
                        Some(&CodexReasoningEffort::High)
                    );
                    let config = resolve_codex_chat_reasoning_config(&routed, &request)
                        .expect("OpenRouter request uses its API-derived contract");
                    let wire = responses_to_chat_completions_with_reasoning(request, Some(&config))
                        .expect("OpenRouter contract converts to the native reasoning object");
                    assert_eq!(wire["reasoning"]["effort"], "max");
                    assert!(wire.get("reasoning_effort").is_none());
                    let ultra_request = json!({
                        "model": model_id,
                        "input": "test",
                        "reasoning": {"effort": "ultra"}
                    });
                    let wire =
                        responses_to_chat_completions_with_reasoning(ultra_request, Some(&config))
                            .expect("OpenRouter Ultra maps separately from native max");
                    assert_eq!(wire["reasoning"]["effort"], "high");
                }
            }
        }
        for (id, settings) in source_settings {
            assert_eq!(providers[&id].settings_config, settings);
        }
    }

    #[test]
    fn persisted_scoped_detection_has_one_canonical_identity_across_compile_projection_and_requests(
    ) {
        use crate::codex_multirouter::projection::effective_settings_for_candidate_with_providers;
        use crate::proxy::providers::{
            codex_reasoning::{capability_fingerprint, CodexModelReasoningCapability},
            resolve_codex_v2_routed_provider,
        };
        use crate::reasoning_capabilities::{
            reasoning_evidence_scope_for_settings, resolve_codex_model_capability_with_library,
        };

        let canonical_model = "public-scoped-detection";
        let wire_model = "wire-scoped-detection";
        let mut source = provider(
            "scoped-detection-source",
            "Scoped detection source",
            "openai_responses",
            json!([{
                "model": canonical_model,
                "upstreamModel": wire_model,
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "high", "max"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string", "parameter": "reasoning_effort",
                        "effortMap": {"low": "low", "high": "high", "max": "max"}
                    },
                    "source": "detection", "confidence": "verified"
                }
            }]),
        );
        let evidence_scope =
            reasoning_evidence_scope_for_settings(&source.settings_config, canonical_model)
                .expect("current endpoint and wire identity provide the detection scope");
        source.settings_config["modelCatalog"]["models"][0]["reasoning"]["evidenceScope"] =
            json!(evidence_scope);
        assert!(
            source.settings_config["modelCatalog"]["models"][0]["reasoning"]
                .get("providerKey")
                .is_none()
        );
        let source_settings = source.settings_config.clone();
        let request_resolution =
            resolve_codex_model_capability_with_library(&source, canonical_model, None, None);
        let source_capability = request_resolution
            .capability
            .expect("persisted endpoint/model-scoped detection remains usable");
        assert_eq!(
            source_capability.provider_key.as_deref(),
            Some(source.id.as_str())
        );
        assert_eq!(
            source_capability.evidence_scope,
            Some(evidence_scope.clone())
        );
        assert_eq!(evidence_scope.model, wire_model);

        let mut route = route("scoped-route", &source.id, CodexModelSelection::All);
        route.label = Some("Different display/provider name".into());
        let routing_plan = plan(vec![route]);
        let mut router = provider("scoped-router", "Router", "openai_responses", json!([]));
        router.settings_config["codexRouting"] =
            serde_json::to_value(&routing_plan).expect("serialize router policy");
        let providers = HashMap::from([(source.id.clone(), source.clone())]);
        let compiled = compile_v2(&routing_plan, &providers).expect("compile current detection");
        let compiled_model = &compiled.model_catalog[0];
        let canonical_json = serde_json::to_value(&source_capability).unwrap();
        assert_eq!(
            compiled_model.capability_summary.reasoning.as_ref(),
            Some(&canonical_json)
        );

        let projected = effective_settings_for_candidate_with_providers(&router, true, &providers)
            .expect("project current target evidence");
        let projected_capability: CodexModelReasoningCapability =
            serde_json::from_value(projected["modelCatalog"]["models"][0]["reasoning"].clone())
                .expect("projected evidence is canonical");
        assert_eq!(projected_capability, source_capability);
        let routed = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": compiled_model.visible_model}),
            &providers,
        )
        .expect("route resolves")
        .expect("declared target is routable");
        assert_ne!(routed.effective_provider.id, source.id);
        let routed_resolution = resolve_codex_model_capability_with_library(
            &routed.effective_provider,
            &routed.upstream_model,
            None,
            None,
        );
        let routed_capability = routed_resolution
            .capability
            .expect("routed evidence exists");
        assert_eq!(routed_capability, source_capability);
        assert_eq!(
            request_resolution.fingerprint,
            capability_fingerprint(&source_capability)
        );
        assert_eq!(
            routed_resolution.fingerprint,
            request_resolution.fingerprint
        );
        assert_eq!(
            capability_fingerprint(&projected_capability),
            request_resolution.fingerprint
        );
        assert_eq!(
            source.settings_config, source_settings,
            "derivation must not rewrite the source inventory"
        );
        assert_eq!(providers[&source.id].settings_config, source_settings);
    }

    #[test]
    fn upstream_official_capability_populates_routed_reasoning_without_inventing_custom_models() {
        // Keep this test focused on the official-model fallback. A provider
        // explicitly identified as Sublyx has its own Responses contract and
        // must not inherit the official cache's effort levels.
        let provider = provider(
            "official-relay",
            "Official relay",
            "openai_chat",
            json!([{
                "model": "gpt-5.6-sol",
                "upstreamModel": "gpt-5.6-sol"
            }]),
        );
        let entry = &provider.settings_config["modelCatalog"]["models"][0];
        let official = vec![json!({
            "slug": "gpt-5.6-sol",
            "supported_reasoning_levels": ["low", "medium", "high"],
            "default_reasoning_level": "medium"
        })];
        let summary = model_capability_summary(&provider, entry, &official);
        assert_eq!(summary.reasoning_source, "official");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportedEfforts")),
            Some(&json!(["low", "medium", "high"]))
        );

        let unknown = json!({"model": "vendor-custom", "upstreamModel": "vendor-custom"});
        let unknown_summary = model_capability_summary(&provider, &unknown, &official);
        assert_eq!(unknown_summary.reasoning_source, "unknown");
        assert!(unknown_summary.reasoning.is_none());
    }

    #[test]
    fn provider_fallback_matches_the_shared_resolver_and_preserves_row_ultra() {
        let mut source = provider(
            "provider-fallback-source",
            "Custom",
            "openai_responses",
            json!([{
                "model": "provider-fallback-custom",
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]),
        );
        source.settings_config["reasoning"] = json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high"],
            "defaultEffort": "high",
            "disableAllowed": false,
            "upstream": {"format": "string", "parameter": "reasoning_effort"},
            "source": "user"
        });
        let expected = crate::reasoning_capabilities::resolve_codex_model_capability_with_library(
            &source,
            "provider-fallback-custom",
            None,
            None,
        );
        let mut routing = plan(vec![route(
            "provider-fallback-route",
            &source.id,
            CodexModelSelection::All,
        )]);
        routing
            .extensions
            .insert("defaultReasoningEffort".into(), json!("ultra"));
        let compiled = compile(&routing, [source]);
        let summary = &compiled.model_catalog[0].capability_summary;
        assert_eq!(summary.reasoning_source, "provider");
        assert_eq!(
            summary.reasoning,
            expected
                .capability
                .map(|value| serde_json::to_value(value).unwrap())
        );
        assert_eq!(
            supported_router_default_effort(&routing, &compiled.model_catalog),
            Some("ultra".into())
        );
        assert_ne!(
            summary.reasoning.as_ref().unwrap()["defaultEffort"],
            "ultra"
        );
    }

    #[test]
    fn capability_summary_uses_builtin_capability_before_legacy_provider_reasoning() {
        let mut provider = provider(
            "deepseek",
            "DeepSeek",
            "openai_responses",
            json!([{"model": "deepseek-v4-pro"}]),
        );
        provider.meta = Some(ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("thinking".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });

        let compiled = compile(
            &plan(vec![route(
                "deepseek-route",
                "deepseek",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.reasoning_source, "builtin");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportedEfforts")),
            Some(&json!(["low", "high", "max"]))
        );
    }

    #[test]
    fn legacy_provider_transport_reasoning_is_not_projected_as_model_capability() {
        for use_provider_meta in [false, true] {
            let mut source = provider(
                "legacy-transport",
                "Legacy transport",
                "openai_chat",
                json!([
                    {"model": "legacy-transport-undeclared"},
                    {"model": "legacy-transport-malformed", "reasoning": {
                        "schemaVersion": 2,
                        "supportStatus": "confirmed_supported"
                    }}
                ]),
            );
            let legacy = CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("thinking".into()),
                ..Default::default()
            };
            if use_provider_meta {
                source.meta.as_mut().unwrap().codex_chat_reasoning = Some(legacy);
            } else {
                source.settings_config["codexChatReasoning"] = json!(legacy);
            }

            let compiled = compile(
                &plan(vec![route(
                    "legacy-transport-route",
                    &source.id,
                    CodexModelSelection::All,
                )]),
                [source],
            );
            assert_eq!(compiled.model_catalog.len(), 2);
            for model in &compiled.model_catalog {
                let summary = &model.capability_summary;
                assert!(summary.reasoning.is_none(), "{}", model.canonical_model);
                assert_eq!(summary.reasoning_source, "unknown");
            }
            assert!(compiled.model_catalog[0]
                .capability_summary
                .declared_reasoning_diagnostic
                .is_none());
            assert_eq!(
                compiled.model_catalog[1]
                    .capability_summary
                    .declared_reasoning_diagnostic,
                Some(json!({"schemaVersion": 2, "supportStatus": "confirmed_supported"}))
            );
        }
    }

    #[test]
    fn capability_summary_uses_maintained_library_capability() {
        let mut provider = provider(
            "openrouter",
            "OpenRouter",
            "openai_responses",
            json!([{"model": "deepseek/deepseek-v4-pro"}]),
        );
        provider.meta = Some(ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("thinking".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        });

        let compiled = compile(
            &plan(vec![route(
                "openrouter-route",
                "openrouter",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.reasoning_source, "library");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportedEfforts")),
            Some(&json!(["max", "high", "low"]))
        );
    }

    #[test]
    fn invalid_model_reasoning_does_not_override_a_valid_builtin_capability() {
        let provider = provider(
            "deepseek",
            "DeepSeek",
            "openai_responses",
            json!([{
                "model": "deepseek-v4-pro",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["ultra"],
                    "defaultEffort": "ultra",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {"ultra": "ultra"}
                    }
                }
            }]),
        );
        let compiled = compile(
            &plan(vec![route(
                "deepseek-route",
                "deepseek",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.reasoning_source, "builtin");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportedEfforts")),
            Some(&json!(["low", "high", "max"]))
        );
    }

    #[test]
    fn explicit_unsupported_model_capability_remains_authoritative() {
        let provider = provider(
            "custom",
            "Custom",
            "openai_responses",
            json!([{
                "model": "deepseek-v4-pro",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_unsupported",
                    "controlKind": "none",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "none",
                        "parameter": "none",
                        "effortMap": {}
                    }
                }
            }]),
        );
        let compiled = compile(
            &plan(vec![route(
                "custom-route",
                "custom",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.reasoning_source, "provider_model");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportStatus")),
            Some(&json!("confirmed_unsupported"))
        );
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("supportedEfforts")),
            Some(&json!([]))
        );
    }

    #[test]
    fn codex_ultra_catalog_override_survives_resolved_projection() {
        let provider = provider(
            "deepseek",
            "DeepSeek",
            "openai_responses",
            json!([{
                "model": "deepseek-v4-pro",
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]),
        );
        let compiled = compile(
            &plan(vec![route(
                "deepseek-route",
                "deepseek",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(summary.reasoning_source, "builtin");
        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("codexUltraOrchestration"))
                .and_then(|value| value.get("enabled")),
            Some(&json!(true))
        );
    }

    #[test]
    fn legacy_sublyx_ultra_overlay_matches_resolved_native_max() {
        let mut provider = provider(
            "sublyx",
            "Sublyx",
            "openai_responses",
            json!([{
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
            }]),
        );
        provider.settings_config["baseUrl"] = json!("https://api.sublyx.org/v1");

        let compiled = compile(
            &plan(vec![route(
                "sublyx-route",
                "sublyx",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("codexUltraOrchestration"))
                .and_then(|value| value.get("providerEffort")),
            Some(&json!("max"))
        );
        assert_eq!(
            summary
                .codex_ultra
                .as_ref()
                .and_then(|value| value.get("providerEffort")),
            Some(&json!("max"))
        );
    }

    #[test]
    fn explicit_sublyx_ultra_xhigh_survives_native_max_projection() {
        let mut provider = provider(
            "sublyx",
            "Sublyx",
            "openai_responses",
            json!([{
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
                "codexUltra": {
                    "enabled": true,
                    "providerEffort": "xhigh",
                    "providerEffortSource": "user"
                }
            }]),
        );
        provider.settings_config["baseUrl"] = json!("https://api.sublyx.org/v1");

        let compiled = compile(
            &plan(vec![route(
                "sublyx-route",
                "sublyx",
                CodexModelSelection::All,
            )]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;

        assert_eq!(
            summary
                .reasoning
                .as_ref()
                .and_then(|value| value.get("codexUltraOrchestration"))
                .and_then(|value| value.get("providerEffort")),
            Some(&json!("xhigh"))
        );
        assert_eq!(
            summary
                .codex_ultra
                .as_ref()
                .and_then(|value| value.get("providerEffort")),
            Some(&json!("xhigh"))
        );
        assert_eq!(
            summary
                .codex_ultra
                .as_ref()
                .and_then(|value| value.get("providerEffortSource")),
            Some(&json!("user"))
        );
    }

    #[test]
    fn dependency_fingerprint_is_order_independent_and_changes_with_effective_inputs() {
        let first = provider(
            "first",
            "First",
            "openai_chat",
            json!([{"model": "first-model"}]),
        );
        let second = provider(
            "second",
            "Second",
            "openai_responses",
            json!([{"model": "second-model"}]),
        );
        let routing_plan = plan(vec![
            route("first-route", "first", CodexModelSelection::All),
            route("second-route", "second", CodexModelSelection::All),
        ]);
        let forward = compile(&routing_plan, [first.clone(), second.clone()]);
        let reverse = compile(&routing_plan, [second.clone(), first.clone()]);
        assert_eq!(
            forward.dependency_fingerprint,
            reverse.dependency_fingerprint
        );

        let protocol_changed = provider(
            "second",
            "Second",
            "openai_chat",
            json!([{"model": "second-model"}]),
        );
        let protocol_compiled = compile(&routing_plan, [first.clone(), protocol_changed]);
        assert_ne!(
            forward.dependency_fingerprint,
            protocol_compiled.dependency_fingerprint
        );

        let model_changed = provider(
            "second",
            "Second",
            "openai_responses",
            json!([{"model": "second-model", "inputModalities": ["text", "image"]}]),
        );
        let model_compiled = compile(&routing_plan, [first, model_changed]);
        assert_ne!(
            forward.dependency_fingerprint,
            model_compiled.dependency_fingerprint
        );

        let sort_changed = provider(
            "second",
            "Second",
            "openai_responses",
            json!([{"model": "second-model", "sortIndex": 1}]),
        );
        let sort_plan = plan(vec![
            route("first-route", "first", CodexModelSelection::All),
            route("second-route", "second", CodexModelSelection::All),
        ]);
        let sort_compiled = compile(
            &sort_plan,
            [
                provider(
                    "first",
                    "First",
                    "openai_chat",
                    json!([{"model": "first-model"}]),
                ),
                sort_changed,
            ],
        );
        assert_eq!(
            forward.dependency_fingerprint,
            sort_compiled.dependency_fingerprint
        );
    }

    #[test]
    fn dependency_fingerprint_tracks_subagent_reasoning_effort_without_changing_main_catalog() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "gpt-5.1", "reasoning": {
                "supported": true,
                "supportedEfforts": ["high", "max"],
                "defaultEffort": "max",
                "upstream": {"format": "responses", "parameter": "reasoning.effort"}
            }}]),
        );
        let mut routing_plan = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::All,
        )]);
        routing_plan
            .extensions
            .insert("defaultReasoningEffort".into(), json!("max"));
        routing_plan
            .extensions
            .insert("subagentReasoningEffort".into(), json!("high"));
        let baseline = compile(&routing_plan, [source.clone()]);
        let mut previous_fingerprint = baseline.dependency_fingerprint.clone();

        for effort in ["max", "profile"] {
            routing_plan
                .extensions
                .insert("subagentReasoningEffort".into(), json!(effort));
            let serialized = serde_json::to_value(&routing_plan).expect("serialize routing plan");
            let crate::codex_multirouter::schema::CodexRoutingDocument::V2(reparsed) =
                crate::codex_multirouter::schema::CodexRoutingDocument::parse(&serialized)
                    .expect("parse routing plan with Sub-Agent effort")
            else {
                panic!("expected schema v2 plan");
            };
            assert_eq!(
                reparsed.extensions.get("subagentReasoningEffort"),
                Some(&json!(effort))
            );
            let compiled = compile(&reparsed, [source.clone()]);
            assert_ne!(
                compiled.dependency_fingerprint, previous_fingerprint,
                "a different Sub-Agent effort must invalidate the role projection"
            );
            assert_eq!(
                compiled.model_catalog, baseline.model_catalog,
                "the Sub-Agent override must not change the main model catalog"
            );
            assert_eq!(compiled.spawn_agent_models, baseline.spawn_agent_models);
            assert_eq!(
                reparsed.extensions.get("defaultReasoningEffort"),
                Some(&json!("max"))
            );
            previous_fingerprint = compiled.dependency_fingerprint.clone();
        }
        assert_ne!(
            previous_fingerprint, baseline.dependency_fingerprint,
            "explicit profile opt-out must differ from the default High policy"
        );
    }

    #[test]
    fn router_order_is_independent_and_survives_catalog_rebuilds() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "a", "sortIndex": 0}, {"model": "b", "sortIndex": 1}, {"model": "new"}]),
        );
        let baseline = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::All,
        )]);
        let mut ordered = baseline.clone();
        ordered
            .extensions
            .insert("modelOrder".into(), json!(["b", "removed", "a", "b"]));
        let compiled = compile(&ordered, [source.clone()]);
        assert_eq!(compiled.visible_models, vec!["b", "a", "new"]);
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .map(|model| model.sort_index)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2)]
        );
        let other = compile(&baseline, [source.clone()]);
        assert_eq!(other.visible_models, vec!["a", "b", "new"]);
        assert!(other
            .model_catalog
            .iter()
            .all(|model| model.sort_index.is_none()));
        assert_ne!(
            compiled.dependency_fingerprint,
            other.dependency_fingerprint
        );
        ordered
            .extensions
            .insert("modelDisplayStyle".into(), json!("model"));
        assert_ne!(
            compiled.dependency_fingerprint,
            compile(&ordered, [source]).dependency_fingerprint
        );
    }

    #[test]
    fn router_order_keeps_provider_blocks_when_custom_order_interleaves_and_inventory_grows() {
        let alpha = provider(
            "alpha",
            "Alpha",
            "openai_responses",
            json!([
                {"model": "a1"}, {"model": "a2"}, {"model": "a3-new"},
                {"model": "a-excluded", "enabled": false}
            ]),
        );
        let beta = provider(
            "beta",
            "Beta",
            "openai_chat",
            json!([{"model": "b1"}, {"model": "b2"}, {"model": "b3-new"}]),
        );
        let mut ordered = plan(vec![
            route("alpha-route", "alpha", CodexModelSelection::All),
            route("beta-route", "beta", CodexModelSelection::All),
        ]);
        ordered.extensions.insert(
            "modelOrder".into(),
            json!(["b1", "a2", "b2", "a1", "removed"]),
        );
        let compiled = compile(&ordered, [beta, alpha]);
        assert_eq!(
            compiled.visible_models,
            vec!["a2", "a1", "a3-new", "b1", "b2", "b3-new"]
        );
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .map(|model| model.target_provider_id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "alpha", "alpha", "beta", "beta", "beta"]
        );
        assert_eq!(
            compiled.routes[0].visible_models,
            vec!["a2", "a1", "a3-new"]
        );
        assert_eq!(
            compiled.routes[1].visible_models,
            vec!["b1", "b2", "b3-new"]
        );
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .map(|model| model.sort_index)
                .collect::<Vec<_>>(),
            (0..6).map(Some).collect::<Vec<_>>()
        );
    }

    #[test]
    fn router_order_groups_one_provider_across_routes_without_collapsing_shared_models() {
        let alpha = provider(
            "alpha",
            "Alpha",
            "openai_responses",
            json!([{"model": "a1"}, {"model": "a2"}, {"model": "shared"}]),
        );
        let beta = provider(
            "beta",
            "Beta",
            "openai_chat",
            json!([{"model": "b1"}, {"model": "shared"}]),
        );
        let ordered = plan(vec![
            route(
                "alpha-first",
                "alpha",
                CodexModelSelection::Include {
                    models: vec!["a1".into(), "shared".into()],
                },
            ),
            route("beta-route", "beta", CodexModelSelection::All),
            route(
                "alpha-later",
                "alpha",
                CodexModelSelection::Include {
                    models: vec!["a2".into()],
                },
            ),
        ]);
        let compiled = compile(&ordered, [alpha, beta]);
        assert_eq!(
            compiled.visible_models,
            vec!["a1", "shared-alpha", "a2", "b1", "shared-beta"]
        );
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .map(|model| model.target_provider_id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "alpha", "alpha", "beta", "beta"]
        );
        assert_eq!(
            compiled.routes[0].visible_models,
            vec!["a1", "shared-alpha"]
        );
        assert_eq!(compiled.routes[1].visible_models, vec!["b1", "shared-beta"]);
        assert_eq!(compiled.routes[2].visible_models, vec!["a2"]);
        assert!(compiled
            .model_catalog
            .iter()
            .all(|model| model.sort_index.is_none()));
        assert_eq!(
            compiled
                .model_catalog
                .iter()
                .filter(|model| model.canonical_model == "shared")
                .count(),
            2
        );
    }

    #[test]
    fn router_order_recovers_unique_identity_but_exact_names_take_precedence() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "alias", "upstreamModel": "wire"}, {"model": "b"}]),
        );
        let mut plan = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::All,
        )]);
        plan.extensions
            .insert("modelOrder".into(), json!(["WIRE", "b", "ALIAS"]));
        assert_eq!(
            compile(&plan, [source.clone()]).visible_models,
            vec!["b", "alias"]
        );
        plan.extensions
            .insert("modelOrder".into(), json!(["WIRE-SOURCE"]));
        assert_eq!(compile(&plan, [source]).visible_models, vec!["alias", "b"]);
    }

    #[test]
    fn router_default_effort_is_only_selected_from_first_models_declared_tiers() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "custom", "reasoning": {
                "supportedEfforts": ["low", "high"], "defaultEffort": "low"
            }}, {"model": "unknown"}]),
        );
        let mut plan = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::All,
        )]);
        plan.extensions
            .insert("defaultReasoningEffort".into(), json!("high"));
        let compiled = compile(&plan, [source.clone()]);
        assert_eq!(
            supported_router_default_effort(&plan, &compiled.model_catalog),
            Some("high".into())
        );
        let native_reasoning = compiled.model_catalog[0]
            .capability_summary
            .reasoning
            .as_ref()
            .expect("provider capability remains available");
        assert_eq!(
            native_reasoning["defaultEffort"], "low",
            "a main-model high preference must not replace the Provider-native default"
        );
        let native_capability: CodexModelReasoningCapability =
            serde_json::from_value(native_reasoning.clone()).expect("native capability");
        assert_eq!(
            resolve_subagent_reasoning_capability(Some(&native_capability)).provider_default_effort,
            Some(CodexReasoningEffort::Low),
            "Sub-Agent model_default still resolves to the Provider-native low default"
        );
        plan.extensions
            .insert("defaultReasoningEffort".into(), json!("xhigh"));
        let unsupported = compile(&plan, [source.clone()]);
        assert_eq!(
            supported_router_default_effort(&plan, &unsupported.model_catalog),
            None
        );
        assert_eq!(
            unsupported.model_catalog[0]
                .capability_summary
                .reasoning
                .as_ref()
                .unwrap()["defaultEffort"],
            "low"
        );
        plan.extensions
            .insert("modelOrder".into(), json!(["unknown", "custom"]));
        assert_eq!(
            supported_router_default_effort(&plan, &compile(&plan, [source]).model_catalog),
            None
        );
    }

    #[test]
    fn router_ultra_default_uses_selectable_orchestration_without_changing_provider_default() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "custom", "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["low", "high"],
                "defaultEffort": "high",
                "disableAllowed": false,
                "upstream": {
                    "format": "string",
                    "parameter": "reasoning_effort",
                    "effortMap": {"low": "low", "high": "high", "max": "high"}
                },
                "codexUltraOrchestration": {"enabled": true},
                "source": "user"
            }}]),
        );
        let original_settings = source.settings_config.clone();
        for version in [None, Some("v2")] {
            let mut plan = plan(vec![route(
                "source-route",
                "source",
                CodexModelSelection::All,
            )]);
            plan.subagent_version = version.map(ToString::to_string);
            plan.extensions
                .insert("defaultReasoningEffort".into(), json!("ultra"));
            let compiled = compile(&plan, [source.clone()]);

            assert_eq!(
                supported_router_default_effort(&plan, &compiled.model_catalog),
                Some("ultra".into()),
                "V2 Ultra is selectable through the resolved orchestration contract"
            );
            let reasoning = compiled.model_catalog[0]
                .capability_summary
                .reasoning
                .as_ref()
                .expect("valid provider reasoning must remain routable");
            assert_eq!(reasoning["defaultEffort"], "high");
            assert_eq!(reasoning["supportedEfforts"], json!(["low", "high"]));
            let capability: crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability =
                serde_json::from_value(reasoning.clone()).expect("canonical capability");
            assert!(
                capability.validate().is_ok(),
                "a Codex-only preference must not invalidate provider-native metadata"
            );
            let resolved =
                crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                    Some(&capability),
                );
            assert!(resolved
                .codex_selectable_efforts
                .contains(&crate::proxy::providers::codex_reasoning::CodexReasoningEffort::Ultra));
            assert!(!resolved
                .provider_accepted_efforts
                .contains(&crate::proxy::providers::codex_reasoning::CodexReasoningEffort::Ultra));
        }
        assert_eq!(source.settings_config, original_settings);
    }

    #[test]
    fn router_ultra_default_requires_v2_and_valid_orchestration_evidence() {
        let reasoning = json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high"],
            "defaultEffort": "high",
            "disableAllowed": false,
            "upstream": {
                "format": "string",
                "parameter": "reasoning_effort",
                "effortMap": {"low": "low", "high": "high", "max": "high"}
            },
            "codexUltraOrchestration": {"enabled": true},
            "source": "user"
        });
        let mut without_orchestration = reasoning.clone();
        without_orchestration
            .as_object_mut()
            .unwrap()
            .remove("codexUltraOrchestration");
        let mut without_max_path = reasoning.clone();
        without_max_path["upstream"]["effortMap"]
            .as_object_mut()
            .unwrap()
            .remove("max");
        let mut disabled_orchestration = reasoning.clone();
        disabled_orchestration["codexUltraOrchestration"]["enabled"] = json!(false);

        for (version, reasoning) in [
            (Some("v1"), reasoning),
            (Some("v2"), without_orchestration),
            (Some("v2"), without_max_path),
            (Some("v2"), disabled_orchestration),
        ] {
            let source = provider(
                "source",
                "Source",
                "openai_responses",
                json!([{"model": "custom", "reasoning": reasoning}]),
            );
            let mut plan = plan(vec![route(
                "source-route",
                "source",
                CodexModelSelection::All,
            )]);
            plan.subagent_version = version.map(ToString::to_string);
            plan.extensions
                .insert("defaultReasoningEffort".into(), json!("ultra"));
            let compiled = compile(&plan, [source]);

            assert_eq!(
                supported_router_default_effort(&plan, &compiled.model_catalog),
                None,
                "Ultra requires a selectable V2 orchestration capability"
            );
            assert_ne!(
                compiled.model_catalog[0]
                    .capability_summary
                    .reasoning
                    .as_ref()
                    .and_then(|reasoning| reasoning.get("defaultEffort"))
                    .and_then(Value::as_str),
                Some("ultra"),
                "rejected preferences must not leak into provider metadata"
            );
        }
    }

    #[test]
    fn router_default_effort_does_not_advertise_mapping_only_levels() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "custom", "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["low", "high"],
                "defaultEffort": "high",
                "disableAllowed": false,
                "upstream": {
                    "format": "string",
                    "parameter": "reasoning_effort",
                    "effortMap": {"low": "low", "high": "high", "max": "high"}
                },
                "codexUltraOrchestration": {"enabled": true},
                "source": "user"
            }}]),
        );
        let mut plan = plan(vec![route(
            "source-route",
            "source",
            CodexModelSelection::All,
        )]);
        plan.extensions
            .insert("defaultReasoningEffort".into(), json!("max"));
        let compiled = compile(&plan, [source]);

        assert_eq!(
            supported_router_default_effort(&plan, &compiled.model_catalog),
            None,
            "an outbound mapping alone must not advertise an extra selectable effort"
        );
        assert_eq!(
            compiled.model_catalog[0]
                .capability_summary
                .reasoning
                .as_ref()
                .unwrap()["defaultEffort"],
            "high"
        );
    }

    #[test]
    fn router_default_effort_keeps_supported_preferences_separate_from_provider_default() {
        let source = provider(
            "source",
            "Source",
            "openai_responses",
            json!([{"model": "custom", "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
                "defaultEffort": "low",
                "disableAllowed": true,
                "upstream": {
                    "format": "string",
                    "parameter": "reasoning_effort",
                    "effortMap": {
                        "none": "none", "minimal": "minimal", "low": "low", "medium": "medium",
                        "high": "high", "xhigh": "xhigh", "max": "max"
                    }
                },
                "source": "user"
            }}]),
        );
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            let mut plan = plan(vec![route(
                "source-route",
                "source",
                CodexModelSelection::All,
            )]);
            plan.extensions
                .insert("defaultReasoningEffort".into(), json!(effort));
            let compiled = compile(&plan, [source.clone()]);

            assert_eq!(
                supported_router_default_effort(&plan, &compiled.model_catalog),
                Some(effort.to_string())
            );
            assert_eq!(
                compiled.model_catalog[0]
                    .capability_summary
                    .reasoning
                    .as_ref()
                    .unwrap()["defaultEffort"],
                "low",
                "supported main preferences must not rewrite the Provider-native default"
            );
        }
    }

    #[test]
    fn dependency_fingerprint_tracks_every_projected_provider_model_field() {
        let plan = plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]);
        let baseline = compile(
            &plan,
            [provider(
                "qwen",
                "Qwen",
                "openai_responses",
                json!([{"model": "qwen3.8"}]),
            )],
        );
        let changes = [
            json!([{"model": "qwen3.8", "displayName": "Qwen 3.8 Updated"}]),
            json!([{"model": "qwen3.8", "contextWindow": 262144}]),
            json!([{"model": "qwen3.8", "inputModalities": ["text", "image"]}]),
            json!([{
                "model": "qwen3.8",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "high", "max"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {"low": "low", "high": "high", "max": "max"}
                    }
                }
            }]),
            json!([{
                "model": "qwen3.8",
                "codexCache": {"cacheMode": "qwen_context_cache"}
            }]),
            json!([{"model": "qwen3.8", "supportsParallelToolCalls": true}]),
            json!([{"model": "qwen3.8", "baseInstructions": "Updated instructions"}]),
            json!([{
                "model": "qwen3.8",
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]),
            json!([{"model": "qwen3.8", "apiFormat": "openai_chat"}]),
            json!([{"model": "qwen3.8", "upstreamModel": "qwen3.8-202608"}]),
            json!([{"model": "qwen3.8", "enabled": false}]),
            json!([{"model": "qwen3.8"}, {"model": "qwen3.9"}]),
        ];

        for changed_models in changes {
            let changed = compile(
                &plan,
                [provider("qwen", "Qwen", "openai_responses", changed_models)],
            );
            assert_ne!(
                baseline.dependency_fingerprint, changed.dependency_fingerprint,
                "every projected Provider model change must invalidate the MultiRouter projection"
            );
        }
    }

    #[test]
    fn compiled_and_diagnostic_serialization_never_contains_provider_secrets() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}]),
        );
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );
        let serialized = serde_json::to_string(&compiled).expect("serialize compiled plan");

        assert!(!serialized.contains("secret-qwen"));
        assert!(!serialized.contains("https://qwen.example/v1"));
        assert!(!serialized.to_ascii_lowercase().contains("apikey"));
        assert!(!compiled.dependency_fingerprint.contains("secret-qwen"));
    }

    #[test]
    fn unavailable_alias_target_is_reported_without_blocking_provider_updates() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}]),
        );
        let mut route = route("router-qwen", "qwen", CodexModelSelection::All);
        route.label = Some("Qwen relay".to_string());
        route
            .aliases
            .insert("ghost".to_string(), "missing-model".to_string());
        let providers = [(provider.id.clone(), provider)].into_iter().collect();

        let compiled = compile_v2(&plan(vec![route]), &providers)
            .expect("stale alias must not block the remaining provider catalog");

        assert_eq!(compiled.visible_models, vec!["qwen3.8"]);
        assert!(compiled.warnings.iter().any(|warning| {
            warning.code == "alias_target_unavailable"
                && warning.route_id.as_deref() == Some("router-qwen")
                && warning.message.contains("Qwen relay")
                && warning.message.contains("Qwen")
        }));
    }

    #[test]
    fn route_without_label_uses_provider_name_for_compiled_display() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8"}]),
        );
        let mut route = route("router-qwen", "qwen", CodexModelSelection::All);
        route.label = None;

        let compiled = compile(&plan(vec![route]), [provider]);

        assert_eq!(compiled.routes[0].label.as_deref(), Some("Qwen"));
    }

    #[test]
    fn dependency_fingerprint_changes_when_upstream_model_mapping_changes() {
        let first = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8", "upstreamModel": "qwen-upstream-a"}]),
        );
        let changed = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{"model": "qwen3.8", "upstreamModel": "qwen-upstream-b"}]),
        );
        let plan = plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]);

        assert_ne!(
            compile(&plan, [first]).dependency_fingerprint,
            compile(&plan, [changed]).dependency_fingerprint
        );
    }

    #[test]
    fn capability_summary_recursively_removes_unknown_secret_fields() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{
                "model": "qwen3.8",
                "reasoning": {
                    "supportStatus": "confirmed_supported",
                    "credentials": {"apiKey": "nested-reasoning-secret"}
                },
                "codexCache": {
                    "cacheMode": "auto_prefix_cache",
                    "promptCacheKey": "private-session-key",
                    "token": "nested-cache-secret"
                }
            }]),
        );
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );
        let serialized = serde_json::to_string(&compiled).expect("serialize compiled plan");

        assert!(!serialized.contains("nested-reasoning-secret"));
        assert!(!serialized.contains("private-session-key"));
        assert!(!serialized.contains("nested-cache-secret"));
        assert!(serialized.contains("declaredReasoningDiagnostic"));
        assert!(compiled.model_catalog[0]
            .capability_summary
            .reasoning
            .is_none());
        assert!(compiled.model_catalog[0]
            .capability_summary
            .declared_reasoning_diagnostic
            .as_ref()
            .is_some_and(|value| value["supportStatus"] == "confirmed_supported"));
        assert!(serialized.contains("auto_prefix_cache"));
    }

    #[test]
    fn reasoning_diagnostic_is_allowlisted_and_drops_instruction_like_metadata() {
        let provider = provider(
            "qwen",
            "Qwen",
            "openai_responses",
            json!([{
                "model": "qwen3.8",
                "reasoning": {
                    "supportStatus": "confirmed_supported",
                    "instructions": "send this hidden instruction to the next model",
                    "prompt": "private prompt text",
                    "metadata": {
                        "apiKey": "diagnostic-secret",
                        "arbitrary": "do not serialize"
                    },
                    "upstream": {
                        "format": "STRING",
                        "parameter": "REASONING_EFFORT",
                        "effortMap": {"high": "high", "private": "secret-value"}
                    }
                }
            }]),
        );
        let compiled = compile(
            &plan(vec![route("router-qwen", "qwen", CodexModelSelection::All)]),
            [provider],
        );
        let summary = &compiled.model_catalog[0].capability_summary;
        let diagnostic = summary
            .declared_reasoning_diagnostic
            .as_ref()
            .expect("malformed reasoning declaration should remain diagnosable");
        let serialized = serde_json::to_string(&compiled).expect("serialize compiled plan");

        assert_eq!(
            diagnostic.get("supportStatus"),
            Some(&json!("confirmed_supported"))
        );
        assert!(diagnostic.get("instructions").is_none());
        assert!(diagnostic.get("prompt").is_none());
        assert!(diagnostic.get("metadata").is_none());
        assert_eq!(
            diagnostic
                .get("upstream")
                .and_then(|upstream| upstream.get("format")),
            Some(&json!("string"))
        );
        assert_eq!(
            diagnostic
                .get("upstream")
                .and_then(|upstream| upstream.get("parameter")),
            Some(&json!("reasoning_effort"))
        );
        assert!(!serialized.contains("hidden instruction"));
        assert!(!serialized.contains("private prompt text"));
        assert!(!serialized.contains("diagnostic-secret"));
        assert!(!serialized.contains("secret-value"));
    }
}
