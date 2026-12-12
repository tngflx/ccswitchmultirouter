use serde_json::Value;
use std::collections::HashMap;

use crate::{
    codex_multirouter::{
        catalog::{lookup_provider_catalog_model, provider_catalog_models, CatalogModelLookup},
        compiler::{compile_provider_v2, CompiledCodexRoutingPlan},
    },
    provider::Provider,
    proxy::providers::{
        codex_provider_upstream_model, codex_request::CodexThirdPartyRequestPolicy,
        explain_codex_responses_upstream_protocol, CodexV2RouteIndex,
    },
};

use super::{ProbeCandidate, TransportKind};

pub fn compile_provider_probe_candidate(provider: &Provider) -> Result<ProbeCandidate, String> {
    if provider.uses_managed_account_auth() {
        return Err("managed or official providers do not use third-party protocol probing".into());
    }

    let configured_model = codex_provider_upstream_model(provider)
        .ok_or_else(|| "Codex provider has no configured model".to_string())?;
    let (public_model, upstream_model) = resolve_primary_model(provider, &configured_model)?;
    compile_provider_probe_candidate_for_model(provider, public_model, upstream_model)
}

pub fn compile_provider_probe_candidates(
    provider: &Provider,
) -> Result<Vec<ProbeCandidate>, String> {
    let Some(catalog_models) = provider_catalog_models(provider) else {
        return compile_provider_probe_candidate(provider).map(|candidate| vec![candidate]);
    };

    let mut candidates = Vec::with_capacity(catalog_models.len());
    for model in catalog_models {
        if model.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(public_model) = string_field(model, &["model", "id", "slug"]) else {
            continue;
        };
        let upstream_model =
            string_field(model, &["upstreamModel", "upstream_model"]).unwrap_or(public_model);
        candidates.push(compile_provider_probe_candidate_for_model(
            provider,
            public_model.to_string(),
            upstream_model.to_string(),
        )?);
    }

    if candidates.is_empty() {
        return Err("Codex provider has no enabled catalog model".to_string());
    }
    Ok(candidates)
}

pub(crate) fn compile_provider_probe_candidate_for_model(
    provider: &Provider,
    public_model: String,
    upstream_model: String,
) -> Result<ProbeCandidate, String> {
    if provider.uses_managed_account_auth() {
        return Err("managed or official providers do not use third-party protocol probing".into());
    }

    let transport = match explain_codex_responses_upstream_protocol(provider)
        .protocol
        .api_format()
    {
        "openai_chat" => TransportKind::OpenAiChat,
        _ => TransportKind::OpenAiResponses,
    };
    let provider_id = string_field(&provider.settings_config, &["codexRouterParentProviderId"])
        .unwrap_or(provider.id.as_str());
    let route_id = string_field(&provider.settings_config, &["codexResolvedRouteId"]);
    // Receipt validation and rebinding must reproduce the exact credential used
    // by the probe without taking a turn in live request rotation.
    let request_policy = CodexThirdPartyRequestPolicy::compile_for_protocol_probe(
        provider,
        &public_model,
        &upstream_model,
    )
    .map_err(|error| error.to_string())?;

    ProbeCandidate::from_request_policy(
        Some(provider_id.to_string()),
        route_id.map(str::to_string),
        public_model,
        upstream_model,
        transport,
        request_policy,
    )
    .map_err(|_| "Codex provider base URL is not a valid absolute URL".to_string())
}

pub fn compile_codex_router_probe_candidates(
    router: &Provider,
    providers: &HashMap<String, Provider>,
) -> Result<Vec<ProbeCandidate>, String> {
    let Some((_, compiled)) = compile_provider_v2(router, providers)
        .map_err(|error| format!("{}: {}", error.code, error.message))?
    else {
        return Ok(Vec::new());
    };
    router_probe_candidates_from_compiled(router, providers, compiled)
}

pub(crate) fn router_probe_candidates_from_compiled(
    router: &Provider,
    providers: &HashMap<String, Provider>,
    compiled: CompiledCodexRoutingPlan,
) -> Result<Vec<ProbeCandidate>, String> {
    let mut candidates = Vec::with_capacity(compiled.model_catalog.len());
    let routes = CodexV2RouteIndex::new(compiled, router, providers);
    for model in &routes.compiled.model_catalog {
        let Some(resolved) = routes
            .resolve(
                router,
                &serde_json::json!({"model": model.visible_model}),
                providers,
                None,
            )
            .map_err(|error| format!("{}: {}", error.code, error.message))?
        else {
            continue;
        };
        let effective = resolved.into_effective_provider();
        if effective.uses_manual_codex_protocol()
            || effective.category.as_deref() == Some("official")
            || effective.uses_managed_account_auth()
        {
            continue;
        }
        candidates.push(compile_provider_probe_candidate_for_model(
            &effective,
            model.visible_model.clone(),
            model.upstream_model.clone(),
        )?);
    }
    Ok(candidates)
}

fn resolve_primary_model(
    provider: &Provider,
    configured_model: &str,
) -> Result<(String, String), String> {
    if provider_catalog_models(provider).is_some() {
        match lookup_provider_catalog_model(provider, configured_model) {
            CatalogModelLookup::Found(model) => {
                if model.get("enabled").and_then(Value::as_bool) == Some(false) {
                    return Err(format!(
                        "Codex provider configured model is disabled in its catalog: {configured_model}"
                    ));
                }
                let Some(public_model) = string_field(model, &["model", "id", "slug"]) else {
                    return Ok((configured_model.to_string(), configured_model.to_string()));
                };
                let upstream_model = string_field(model, &["upstreamModel", "upstream_model"])
                    .unwrap_or(public_model);
                return Ok((public_model.to_string(), upstream_model.to_string()));
            }
            CatalogModelLookup::Ambiguous => {
                return Err(format!(
                    "Codex provider configured model is ambiguous in its catalog: {configured_model}"
                ));
            }
            CatalogModelLookup::Missing => {}
        }
    }
    Ok((configured_model.to_string(), configured_model.to_string()))
}

fn string_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}
