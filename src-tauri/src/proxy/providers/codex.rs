//! Codex (OpenAI) Provider Adapter
//!
//! 仅透传模式，支持直连 OpenAI API
//!
//! ## 客户端检测
//! 支持检测官方 Codex 客户端 (codex_vscode, codex_cli_rs)

use super::codex_reasoning::{CapabilityConfidence, CodexReasoningEffort};
use super::{AuthInfo, AuthStrategy, ProviderAdapter};
use crate::codex_multirouter::catalog::{
    has_api_key_group_alias_marker, is_generated_api_key_group_model,
    lookup_provider_catalog_model, provider_catalog_models, CatalogModelLookup,
};
use crate::codex_multirouter::compiler::{
    compile_provider_v2, CodexRoutingCompileError, CompiledCodexModel, CompiledCodexRoute,
    CompiledCodexRoutingPlan,
};
use crate::codex_multirouter::protocol_capability::{
    provider_api_transport_declaration_for_model, ProviderApiTransportDeclaration,
};
use crate::codex_multirouter::provider_set::codex_model_follows_automatic_protocol;
use crate::codex_multirouter::schema::{CodexRouteAuthPolicy, CodexRouteAuthSource};
use crate::provider::{
    AuthBinding, AuthBindingSource, CodexCacheConfig, CodexChatReasoningConfig,
    CodexOfficialAuthMode, Provider, ProviderMeta,
};
use crate::proxy::codex_reasoning_controls::CodexReasoningProjection;
use crate::proxy::error::ProxyError;
use crate::proxy::providers::codex_oauth_auth::{CodexAccountPoolPolicy, NATIVE_CODEX_ACCOUNT_ID};
use crate::{
    database::Database,
    protocol_compatibility::{
        HistoryReplay, ProbeCandidate, ProbeReadiness, ProbeStageStatus, ProbeTargetKey,
        ProtocolCompatibilityRecord, ReasoningProjection, ToolSchemaDialect, ToolSchemaEvidence,
        TransportKind, PROBE_PROFILE_VERSION,
    },
};
use regex::Regex;
use serde_json::{Map, Value as JsonValue};
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
};
use toml::Value as TomlValue;
use uuid::Uuid;

const CODEX_ROUTER_PARENT_PROVIDER_ID: &str = "codexRouterParentProviderId";
const CODEX_ROUTER_PARENT_PROVIDER_NAME: &str = "codexRouterParentProviderName";
const CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION: &str = "codexRouterPlaintextV2Collaboration";
const CODEX_RESOLVED_TARGET_PROVIDER_ID: &str = "codexResolvedTargetProviderId";
const CODEX_RESOLVED_TARGET_PROVIDER_NAME: &str = "codexResolvedTargetProviderName";
const CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE: &str = "codexResolvedUpstreamModelOverride";
const CODEX_NATIVE_AUTH_PASSTHROUGH: &str = "codexNativeAuthPassthrough";
pub(crate) const CODEX_ACCOUNT_POOL_ENABLED: &str = "codexAccountPoolEnabled";
const QWEN_VLLM_MIN_OUTPUT_TOKENS: u64 = 2_048;
const RETIRED_QWEN_VLLM_DEFAULT_OUTPUT_TOKENS: u64 = 32_768;

static CODEX_API_KEY_GROUP_CURSORS: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

enum CodexGroupedKeys {
    NotScoped,
    Resolved(Vec<String>),
    Unresolvable(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexCredentialSelection {
    Request { include_alternates: bool },
    ProtocolProbe,
    ProtocolLookup,
}

impl CodexCredentialSelection {
    fn includes_alternates(self) -> bool {
        matches!(
            self,
            Self::Request {
                include_alternates: true
            }
        )
    }
}

/// Codex Desktop 看到的 MultiRouter 认证门面。
///
/// 该枚举只描述 Codex 到 CCSM 本地代理这一跳如何携带认证，不描述最终上游
/// 使用哪个账号。最终凭据所有权仍由每次请求解析出的 route 决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexMultiRouterAuthFacade {
    /// 至少一条启用 route 可能复用 Codex Desktop 当前登录。
    NativeMixed,
    /// 所有启用 route 的凭据都由 CCSM 或目标 provider 管理。
    ///
    /// live 门面仍保留 `requires_openai_auth = true` 和 `PROXY_MANAGED`，让
    /// Codex Desktop 继续显示账号/用量/退出登录，同时实际出站凭据仍由 CCSM 接管。
    FullyManaged,
    /// 旧配置缺少足够信息，投影层必须保留现有 live 认证门面。
    LegacyPreserved,
}

/// Read a route's authentication owner across the v1 and v2 schemas.
///
/// v1 stored this under `upstream.auth.source`; v2 stores it in the top-level
/// `authPolicy.source` (with `auth`/`auth_policy` kept for compatibility).
pub(crate) fn codex_route_auth_source(route: &JsonValue) -> Option<&str> {
    let upstream_auth = route.get("upstream").and_then(|value| value.get("auth"));
    [
        route.get("authPolicy"),
        route.get("auth_policy"),
        upstream_auth,
        route.get("auth"),
    ]
    .into_iter()
    .flatten()
    .find_map(|auth| {
        auth.get("source")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|source| !source.is_empty())
    })
}

fn codex_route_auth_provider(route: &JsonValue) -> Option<&str> {
    let upstream_auth = route.get("upstream").and_then(|value| value.get("auth"));
    [
        route.get("authPolicy"),
        route.get("auth_policy"),
        upstream_auth,
        route.get("auth"),
    ]
    .into_iter()
    .flatten()
    .find_map(|auth| {
        auth.get("authProvider")
            .or_else(|| auth.get("auth_provider"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
    })
}

fn classify_codex_official_auth_facade(
    auth: Option<&crate::provider::CodexOfficialAuthConfig>,
    pool_policy: Option<&CodexAccountPoolPolicy>,
) -> CodexMultiRouterAuthFacade {
    match auth.map(|config| &config.mode) {
        None | Some(CodexOfficialAuthMode::DesktopCurrentLogin) => {
            CodexMultiRouterAuthFacade::NativeMixed
        }
        Some(CodexOfficialAuthMode::ManagedOauth) => CodexMultiRouterAuthFacade::FullyManaged,
        Some(CodexOfficialAuthMode::AccountPool) => match pool_policy {
            Some(policy) => {
                if policy.enabled
                    && policy
                        .entries
                        .iter()
                        .any(|entry| entry.enabled && entry.account_id == NATIVE_CODEX_ACCOUNT_ID)
                {
                    CodexMultiRouterAuthFacade::NativeMixed
                } else {
                    CodexMultiRouterAuthFacade::FullyManaged
                }
            }
            None => CodexMultiRouterAuthFacade::LegacyPreserved,
        },
    }
}

/// Classify the Codex Desktop authentication facade for either the canonical
/// OpenAI Official Provider or a MultiRouter. The optional Provider map lets a
/// Router read the latest Provider-owned official auth without rewriting its
/// persisted routes.
pub fn classify_codex_provider_auth_facade(
    provider: &Provider,
    providers_by_id: Option<&HashMap<String, Provider>>,
    pool_policy: Option<&CodexAccountPoolPolicy>,
) -> CodexMultiRouterAuthFacade {
    if is_canonical_codex_official_provider(provider) {
        return classify_codex_official_auth_facade(
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.codex_official_auth.as_ref()),
            pool_policy,
        );
    }

    let Some(routing) = provider.settings_config.get("codexRouting") else {
        return CodexMultiRouterAuthFacade::LegacyPreserved;
    };
    if routing
        .get("enabled")
        .and_then(JsonValue::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return CodexMultiRouterAuthFacade::LegacyPreserved;
    }
    let Some(routes) = routing.get("routes").and_then(JsonValue::as_array) else {
        return CodexMultiRouterAuthFacade::LegacyPreserved;
    };

    let mut has_enabled_route = false;
    let mut needs_native_auth = false;
    let mut has_ambiguous_auth = false;

    for route in routes {
        if route
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .is_some_and(|enabled| !enabled)
        {
            continue;
        }
        has_enabled_route = true;
        let provider_owned_facade = codex_route_target_provider_id_from_route(route)
            .and_then(|target_provider_id| providers_by_id?.get(target_provider_id))
            .filter(|target_provider| is_canonical_codex_official_provider(target_provider))
            .and_then(|target_provider| {
                target_provider
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.codex_official_auth.as_ref())
            })
            .map(|auth| classify_codex_official_auth_facade(Some(auth), pool_policy));
        if let Some(facade) = provider_owned_facade {
            match facade {
                CodexMultiRouterAuthFacade::NativeMixed => needs_native_auth = true,
                CodexMultiRouterAuthFacade::FullyManaged => {}
                CodexMultiRouterAuthFacade::LegacyPreserved => has_ambiguous_auth = true,
            }
            continue;
        }
        let source = codex_route_auth_source(route);
        match source {
            Some("native_codex_auth") => needs_native_auth = true,
            Some("account_pool") => match pool_policy {
                Some(policy) => {
                    needs_native_auth |= policy.enabled
                        && policy.entries.iter().any(|entry| {
                            entry.enabled && entry.account_id == NATIVE_CODEX_ACCOUNT_ID
                        });
                }
                None => has_ambiguous_auth = true,
            },
            Some("provider_config" | "managed_account" | "managed_codex_oauth") => {}
            Some(_) | None => has_ambiguous_auth = true,
        }
    }

    if needs_native_auth {
        CodexMultiRouterAuthFacade::NativeMixed
    } else if !has_enabled_route || has_ambiguous_auth {
        CodexMultiRouterAuthFacade::LegacyPreserved
    } else {
        CodexMultiRouterAuthFacade::FullyManaged
    }
}

/// Backward-compatible Router-only entry point for callers that do not have a
/// Provider snapshot. New service code should use
/// [`classify_codex_provider_auth_facade`].
#[cfg(test)]
pub fn classify_codex_multirouter_auth_facade(
    provider: &Provider,
    pool_policy: Option<&CodexAccountPoolPolicy>,
) -> CodexMultiRouterAuthFacade {
    classify_codex_provider_auth_facade(provider, None, pool_policy)
}

/// 判断 route 是否由 ChatGPT Codex 官方 backend 提供原生能力。
pub(crate) fn codex_route_uses_official_agent_backend(route: &JsonValue) -> bool {
    codex_route_auth_source(route).is_some_and(|source| {
        matches!(
            source.to_ascii_lowercase().as_str(),
            "native_codex_auth" | "managed_codex_oauth" | "managed_account" | "account_pool"
        )
    }) || codex_route_auth_provider(route)
        .is_some_and(|provider| provider.eq_ignore_ascii_case("codex_oauth"))
}

/// 官方 Codex 客户端 User-Agent 正则
#[allow(dead_code)]
static CODEX_CLIENT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(codex_vscode|codex_cli_rs)/[\d.]+").unwrap());

/// Codex 适配器
pub struct CodexAdapter;

/// Codex `/responses` 请求在真实上游侧应使用的协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexResponsesUpstreamProtocol {
    /// 直接透传 OpenAI Responses API。
    Responses,
    /// 在本地把 Responses 转成 OpenAI Chat Completions。
    Chat,
    /// 在本地把 Responses 转成 OpenAI Messages。
    Messages,
    /// 在本地把 Responses 转成 Anthropic Messages。
    Anthropic,
}

impl CodexResponsesUpstreamProtocol {
    /// 输出前后端共用的协议枚举字符串，避免状态页和运行态口径分叉。
    pub fn api_format(self) -> &'static str {
        match self {
            Self::Responses => "openai_responses",
            Self::Chat => "openai_chat",
            Self::Messages => "openai_messages",
            Self::Anthropic => "anthropic",
        }
    }
}

/// 解释 Codex `/responses` 请求为何会命中某种上游协议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexResponsesUpstreamDecision {
    pub protocol: CodexResponsesUpstreamProtocol,
    pub source: &'static str,
    pub detail: String,
}

impl CodexResponsesUpstreamDecision {
    /// 构造协议决策，统一收口状态页与运行态共享字段。
    fn new(
        protocol: CodexResponsesUpstreamProtocol,
        source: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            source,
            detail: detail.into(),
        }
    }
}

/// 解释当前 provider 的 `/responses` 请求在真实上游会走哪种协议。
///
/// 这是 Codex MultiRouter 关于协议选择的单一真理来源：
/// - forwarder 运行时通过它判断是否做 responses->chat/messages 转换；
/// - 诊断/状态页也通过它解释“为什么这么走”。
pub fn explain_codex_responses_upstream_protocol(
    provider: &Provider,
) -> CodexResponsesUpstreamDecision {
    if provider_is_managed_codex_oauth(provider) {
        return CodexResponsesUpstreamDecision::new(
            CodexResponsesUpstreamProtocol::Responses,
            "managed_codex_oauth",
            "托管 Codex OAuth 固定直连 chatgpt.com/backend-api/codex/responses",
        );
    }

    if let Some(base_url) = provider_codex_base_url(provider) {
        if let Some(protocol) = zhipu_codex_endpoint_protocol(&base_url) {
            return CodexResponsesUpstreamDecision::new(
                protocol,
                match protocol {
                    CodexResponsesUpstreamProtocol::Responses => "native_responses_url",
                    CodexResponsesUpstreamProtocol::Chat => "known_chat_completions_only_url",
                    _ => unreachable!("Zhipu exposes only Responses or Chat endpoints"),
                },
                format!("base_url={base_url} 命中智谱协议专用端点"),
            );
        }
    }

    if let Some(api_format) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
    {
        return CodexResponsesUpstreamDecision::new(
            codex_upstream_protocol_from_api_format(api_format),
            "provider_meta_api_format",
            format!("meta.apiFormat={api_format}"),
        );
    }

    if let Some(api_format) = provider
        .settings_config
        .get("api_format")
        .and_then(|value| value.as_str())
    {
        return CodexResponsesUpstreamDecision::new(
            codex_upstream_protocol_from_api_format(api_format),
            "settings_api_format",
            format!("settings_config.api_format={api_format}"),
        );
    }

    if let Some(api_format) = provider
        .settings_config
        .get("apiFormat")
        .and_then(|value| value.as_str())
    {
        return CodexResponsesUpstreamDecision::new(
            codex_upstream_protocol_from_api_format(api_format),
            "settings_api_format",
            format!("settings_config.apiFormat={api_format}"),
        );
    }

    if let Some(base_url) = provider_codex_base_url(provider) {
        if is_known_chat_completions_only_url(&base_url) {
            return CodexResponsesUpstreamDecision::new(
                CodexResponsesUpstreamProtocol::Chat,
                "known_chat_completions_only_url",
                format!("base_url={base_url} 命中已知 Chat Completions-only 上游"),
            );
        }
    }

    if let Some(wire_api) = provider
        .settings_config
        .get("config")
        .and_then(|value| value.as_str())
        .and_then(extract_codex_wire_api_from_toml)
    {
        return CodexResponsesUpstreamDecision::new(
            codex_upstream_protocol_from_api_format(&wire_api),
            "config_wire_api",
            format!("config.toml wire_api={wire_api}"),
        );
    }

    CodexResponsesUpstreamDecision::new(
        CodexResponsesUpstreamProtocol::Responses,
        "default_responses",
        "未发现 chat/messages 信号，保持原生 Responses 透传",
    )
}

/// Whether this Codex provider's real upstream should be called through
/// OpenAI Chat Completions, even if the local Codex client is talking to CC
/// Switch through the Responses API.
pub fn codex_provider_uses_chat_completions(provider: &Provider) -> bool {
    matches!(
        explain_codex_responses_upstream_protocol(provider).protocol,
        CodexResponsesUpstreamProtocol::Chat
    )
}

pub fn should_convert_codex_responses_to_chat(provider: &Provider, endpoint: &str) -> bool {
    is_codex_responses_endpoint(endpoint)
        && matches!(
            explain_codex_responses_upstream_protocol(provider).protocol,
            CodexResponsesUpstreamProtocol::Chat
        )
}

/// Whether this effective provider can return a native Responses compaction item.
///
/// Only the official ChatGPT backend is known to support the private compaction
/// payload. Third-party routes may opt in through the route's
/// `capabilities.supportsRemoteCompaction` field; absent that declaration they
/// need CCSwitchMulti's compaction response adapter.
pub fn codex_route_supports_responses_compaction(provider: &Provider) -> bool {
    if is_codex_official_provider(provider) {
        return true;
    }

    if provider
        .settings_config
        .get("codexResolvedRouteId")
        .and_then(JsonValue::as_str)
        == Some("router-codex-official")
    {
        return true;
    }

    let Some(capabilities) = provider.settings_config.get("codexResolvedCapabilities") else {
        return false;
    };
    for key in ["supportsRemoteCompaction", "supports_remote_compaction"] {
        if let Some(value) = capabilities.get(key).and_then(JsonValue::as_bool) {
            return value;
        }
    }
    false
}

/// Whether this MultiRouter must use the managed V2 agent-delivery contract.
///
/// A future child may use any enabled route. If one route is third-party or its
/// credential ownership is ambiguous, CCSwitchMulti must remove `message.encrypted`
/// from the non-reserved `agents.*` tool schema before the parent model call. Codex
/// may still place that plaintext argument in an `encrypted_content` container;
/// the third-party child boundary projects it back to a standard user message.
/// Resolved providers retain the request-local marker so retry materialization
/// cannot erase the contract.
pub fn codex_multirouter_needs_plaintext_v2_collaboration(provider: &Provider) -> bool {
    provider
        .settings_config
        .get(CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION)
        .and_then(JsonValue::as_bool)
        == Some(true)
        || codex_routing_needs_plaintext_v2_collaboration(
            provider.settings_config.get("codexRouting"),
        )
}

fn codex_routing_needs_plaintext_v2_collaboration(routing: Option<&JsonValue>) -> bool {
    let Some(routing) = routing else {
        return false;
    };
    if routing
        .get("enabled")
        .and_then(JsonValue::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }
    let Some(routes) = routing
        .get("routes")
        .and_then(JsonValue::as_array)
        .or_else(|| routing.as_array())
    else {
        return false;
    };

    routes.iter().any(|route| {
        route
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true)
            && !codex_route_uses_official_agent_backend(route)
    })
}

/// Whether this provider should expose the OpenAI provider name to Codex.
///
/// Codex decides remote vs local compaction from the model provider `name`
/// (`is_openai()`), not from CCSM route capabilities. Third-party providers must
/// therefore stay on a non-OpenAI name by default. Official OAuth-only
/// MultiRouter buckets keep remote compaction, while any third-party or mixed
/// bucket falls back to local unless the user explicitly opts in. The legacy UI
/// toggle records `name = "OpenAI"` in the provider's Codex TOML, so we honor
/// that marker and a structured provider setting too.
pub(crate) fn codex_provider_remote_compaction_enabled(provider: &Provider) -> bool {
    for key in [
        "codexRemoteCompaction",
        "remoteCompaction",
        "remote_compaction",
    ] {
        if provider
            .settings_config
            .get(key)
            .and_then(JsonValue::as_bool)
            == Some(true)
        {
            return true;
        }
    }

    if let Some(config_text) = provider
        .settings_config
        .get("config")
        .and_then(JsonValue::as_str)
    {
        if let Ok(doc) = config_text.parse::<TomlValue>() {
            if let Some(provider_id) = doc.get("model_provider").and_then(TomlValue::as_str) {
                if doc
                    .get("model_providers")
                    .and_then(|providers| providers.get(provider_id))
                    .and_then(|entry| entry.get("name"))
                    .and_then(TomlValue::as_str)
                    .is_some_and(|name| name.trim() == "OpenAI")
                {
                    return true;
                }
            }
        }
    }

    // Keep remote compaction for official OAuth-only MultiRouter buckets by
    // default, but never for third-party or mixed buckets. A route capability
    // can explicitly claim native compaction support without OAuth.
    let Some(routing) = provider.settings_config.get("codexRouting") else {
        return false;
    };
    if routing
        .get("enabled")
        .and_then(JsonValue::as_bool)
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }
    let Some(routes) = routing
        .get("routes")
        .and_then(JsonValue::as_array)
        .or_else(|| routing.as_array())
    else {
        return false;
    };
    let enabled_routes = routes
        .iter()
        .filter(|route| {
            route
                .get("enabled")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();
    if enabled_routes.is_empty() {
        return false;
    }
    enabled_routes.iter().all(|route| {
        if let Some(supports) = route
            .pointer("/capabilities/supportsRemoteCompaction")
            .or_else(|| route.pointer("/capabilities/supports_remote_compaction"))
            .and_then(JsonValue::as_bool)
        {
            return supports;
        }
        codex_route_uses_official_agent_backend(route)
    })
}

pub fn should_convert_codex_responses_to_messages(provider: &Provider, endpoint: &str) -> bool {
    is_codex_responses_endpoint(endpoint)
        && matches!(
            explain_codex_responses_upstream_protocol(provider).protocol,
            CodexResponsesUpstreamProtocol::Messages
        )
}

/// 根据 Codex 请求体里的 `model` 字段，把复合 provider 解析成本次真实上游 provider。
///
/// 新 schema 使用 `settings_config.codexRouting`；旧的 `codexModelRoutes` / `modelRoutes`
/// 仍然只读兼容，便于本地旧配置在 UI 保存前继续可用。函数不访问数据库，也不改变当前
/// CC Switch provider，避免聊天窗口切模型时反向触发 GUI 当前供应商切换。
pub fn resolve_codex_model_routed_provider(
    provider: &Provider,
    body: &JsonValue,
) -> Option<Provider> {
    resolve_codex_model_routed_providers(provider, body)
        .into_iter()
        .next()
}

#[derive(Debug, Clone)]
pub struct ResolvedCodexRoute {
    pub route_id: String,
    pub target_provider_id: String,
    pub visible_model: String,
    pub canonical_model: String,
    pub upstream_model: String,
    pub api_format: String,
    pub api_format_source: String,
    pub auth_owner: String,
    pub dependency_fingerprint: String,
    pub matched_by: &'static str,
    pub effective_provider: Provider,
}

impl ResolvedCodexRoute {
    pub fn into_effective_provider(mut self) -> Provider {
        let settings = self
            .effective_provider
            .settings_config
            .as_object_mut()
            .expect("effective Codex provider settings must be an object");
        settings.insert(
            "codexRoutingDependencyFingerprint".to_string(),
            JsonValue::String(self.dependency_fingerprint),
        );
        if !self.visible_model.is_empty() {
            settings.insert(
                "codexResolvedVisibleModel".to_string(),
                JsonValue::String(self.visible_model),
            );
        }
        if !self.canonical_model.is_empty() {
            settings.insert(
                "codexResolvedCanonicalModel".to_string(),
                JsonValue::String(self.canonical_model),
            );
        }
        if !self.upstream_model.is_empty() {
            settings.insert(
                CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.to_string(),
                JsonValue::String(self.upstream_model),
            );
        }
        settings.insert(
            CODEX_RESOLVED_TARGET_PROVIDER_ID.to_string(),
            JsonValue::String(self.target_provider_id),
        );
        settings.insert(
            "codexResolvedRouteId".to_string(),
            JsonValue::String(self.route_id),
        );
        settings.insert(
            "codexResolvedApiFormat".to_string(),
            JsonValue::String(self.api_format),
        );
        settings.insert(
            "codexResolvedApiFormatSource".to_string(),
            JsonValue::String(self.api_format_source),
        );
        settings.insert(
            "codexResolvedAuthOwner".to_string(),
            JsonValue::String(self.auth_owner),
        );
        settings.insert(
            "codexResolvedMatchedBy".to_string(),
            JsonValue::String(self.matched_by.to_string()),
        );
        self.effective_provider
    }
}

/// Resolve a schema-v2 route exclusively from the declarative plan and the latest target
/// Providers. Legacy plans return `Ok(None)` so callers can keep using the read-only v1 path.
pub fn resolve_codex_v2_routed_provider(
    router_provider: &Provider,
    body: &JsonValue,
    providers: &HashMap<String, Provider>,
) -> Result<Option<ResolvedCodexRoute>, CodexRoutingCompileError> {
    resolve_codex_v2_raw_passthrough_provider(router_provider, body, providers, None)
}

/// Resolve raw OpenAI-compatible endpoints through schema v2 without falling back to legacy
/// route probes. An explicit route id wins; otherwise only a model already present in the compiled
/// catalog may select a route. Unknown or model-less requests fail closed.
pub fn resolve_codex_v2_raw_passthrough_provider(
    router_provider: &Provider,
    body: &JsonValue,
    providers: &HashMap<String, Provider>,
    explicit_route_id: Option<&str>,
) -> Result<Option<ResolvedCodexRoute>, CodexRoutingCompileError> {
    let Some((_plan, compiled)) = compile_provider_v2(router_provider, providers)? else {
        return Ok(None);
    };
    CodexV2RouteIndex::new(compiled, router_provider, providers).resolve(
        router_provider,
        body,
        providers,
        explicit_route_id,
    )
}

pub(crate) struct CodexV2RouteIndex {
    pub(crate) compiled: CompiledCodexRoutingPlan,
    enabled_routes_by_id: HashMap<String, usize>,
    models_by_name: HashMap<String, (usize, usize)>,
    route_auth: Vec<Option<CodexV2RouteAuth>>,
    plaintext_v2_collaboration: bool,
}

impl CodexV2RouteIndex {
    pub(crate) fn new(
        compiled: CompiledCodexRoutingPlan,
        router_provider: &Provider,
        providers: &HashMap<String, Provider>,
    ) -> Self {
        let route_positions = compiled
            .routes
            .iter()
            .enumerate()
            .map(|(index, route)| (route.id.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut enabled_routes_by_id = HashMap::new();
        let mut route_auth = Vec::with_capacity(compiled.routes.len());
        for (index, route) in compiled.routes.iter().enumerate() {
            if route.enabled {
                enabled_routes_by_id
                    .entry(route.id.to_ascii_lowercase())
                    .or_insert(index);
            }
            route_auth.push(
                providers
                    .get(&route.target_provider_id)
                    .map(|target| CodexV2RouteAuth::new(target, &route.auth_policy)),
            );
        }
        let mut models_by_name = HashMap::with_capacity(compiled.model_catalog.len());
        for (index, model) in compiled.model_catalog.iter().enumerate() {
            let route_index = route_positions[model.route_id.as_str()];
            models_by_name
                .entry(model.visible_model.to_ascii_lowercase())
                .or_insert((route_index, index));
        }
        Self {
            compiled,
            enabled_routes_by_id,
            models_by_name,
            route_auth,
            plaintext_v2_collaboration: codex_routing_needs_plaintext_v2_collaboration(
                router_provider.settings_config.get("codexRouting"),
            ),
        }
    }

    pub(crate) fn resolve(
        &self,
        router_provider: &Provider,
        body: &JsonValue,
        providers: &HashMap<String, Provider>,
        explicit_route_id: Option<&str>,
    ) -> Result<Option<ResolvedCodexRoute>, CodexRoutingCompileError> {
        let request_model = body
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let exact =
            request_model.and_then(|model| self.models_by_name.get(&model.to_ascii_lowercase()));
        let (route_index, model, matched_by) = if let Some(route_id) = explicit_route_id {
            let Some(&route_index) = self
                .enabled_routes_by_id
                .get(&route_id.trim().to_ascii_lowercase())
            else {
                return Ok(None);
            };
            let model = exact
                .filter(|&&(model_route_index, _)| model_route_index == route_index)
                .map(|&(_, index)| &self.compiled.model_catalog[index]);
            (route_index, model, "explicit_route_id")
        } else if let Some(&(route_index, model_index)) = exact {
            (
                route_index,
                Some(&self.compiled.model_catalog[model_index]),
                "exact",
            )
        } else {
            return Ok(None);
        };
        let route = &self.compiled.routes[route_index];
        let (target_provider, auth) = providers
            .get(&route.target_provider_id)
            .zip(self.route_auth[route_index].as_ref())
            .ok_or_else(|| CodexRoutingCompileError {
                code: "target_provider_missing".to_string(),
                message: format!(
                    "route `{}` target provider `{}` does not exist",
                    route.id, route.target_provider_id
                ),
            })?;
        let plaintext_v2_collaboration = self.plaintext_v2_collaboration
            || router_provider
                .settings_config
                .get(CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION)
                .and_then(JsonValue::as_bool)
                == Some(true);
        Ok(Some(build_resolved_codex_v2_route(
            router_provider,
            &self.compiled.dependency_fingerprint,
            route,
            request_model,
            model,
            matched_by,
            target_provider,
            auth,
            plaintext_v2_collaboration,
        )))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_resolved_codex_v2_route(
    router_provider: &Provider,
    dependency_fingerprint: &str,
    route: &CompiledCodexRoute,
    request_model: Option<&str>,
    compiled_model: Option<&CompiledCodexModel>,
    matched_by: &'static str,
    target_provider: &Provider,
    auth: &CodexV2RouteAuth,
    plaintext_v2_collaboration: bool,
) -> ResolvedCodexRoute {
    let visible_model = request_model.unwrap_or_default().to_string();
    let canonical_model = compiled_model
        .map(|model| model.canonical_model.clone())
        .unwrap_or_else(|| visible_model.clone());
    let upstream_model = compiled_model
        .map(|model| model.upstream_model.clone())
        .unwrap_or_else(|| visible_model.clone());
    let mut effective_provider = materialize_codex_v2_provider(
        router_provider,
        route,
        target_provider,
        &visible_model,
        &canonical_model,
        &upstream_model,
        compiled_model,
        matched_by,
        auth,
        plaintext_v2_collaboration,
    );
    let (api_format, api_format_source) = compiled_model
        .map(|model| (model.api_format.clone(), model.api_format_source.clone()))
        .unwrap_or_else(|| {
            let protocol = explain_codex_responses_upstream_protocol(&effective_provider);
            (
                protocol.protocol.api_format().to_string(),
                "provider".to_string(),
            )
        });
    // The auth policy may change provider classification, but never owns protocol. Reapply the
    // compiler's effective model/provider format after auth materialization.
    let meta = effective_provider
        .meta
        .get_or_insert_with(ProviderMeta::default);
    meta.api_format = Some(api_format.clone());

    ResolvedCodexRoute {
        route_id: route.id.clone(),
        target_provider_id: route.target_provider_id.clone(),
        visible_model,
        canonical_model,
        upstream_model,
        api_format,
        api_format_source,
        auth_owner: codex_v2_auth_owner(&auth.policy),
        dependency_fingerprint: dependency_fingerprint.to_string(),
        matched_by,
        effective_provider,
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_codex_v2_provider(
    router_provider: &Provider,
    route: &CompiledCodexRoute,
    target_provider: &Provider,
    request_model: &str,
    canonical_model: &str,
    upstream_model: &str,
    compiled_model: Option<&CompiledCodexModel>,
    matched_by: &str,
    auth: &CodexV2RouteAuth,
    plaintext_v2_collaboration: bool,
) -> Provider {
    let mut materialized = target_provider.clone();
    materialized.id = format!("{}::route::{}", router_provider.id, route.id);
    materialized.name = route
        .label
        .clone()
        .unwrap_or_else(|| target_provider.name.clone());
    let mut settings = match std::mem::take(&mut materialized.settings_config) {
        JsonValue::Object(settings) => settings,
        _ => Map::new(),
    };
    settings.insert(
        CODEX_ROUTER_PARENT_PROVIDER_ID.to_string(),
        JsonValue::String(router_provider.id.clone()),
    );
    settings.insert(
        CODEX_ROUTER_PARENT_PROVIDER_NAME.to_string(),
        JsonValue::String(router_provider.name.clone()),
    );
    settings.insert(
        CODEX_RESOLVED_TARGET_PROVIDER_ID.to_string(),
        JsonValue::String(target_provider.id.clone()),
    );
    // Route IDs and labels are presentation/request identity, not the
    // provider platform. Keep the current target's original name available to
    // capability resolution without introducing another persisted source.
    settings.insert(
        CODEX_RESOLVED_TARGET_PROVIDER_NAME.to_string(),
        JsonValue::String(target_provider.name.clone()),
    );
    settings.insert(
        "codexResolvedRouteId".to_string(),
        JsonValue::String(route.id.clone()),
    );
    settings.insert(
        "codexResolvedRouteMatched".to_string(),
        JsonValue::Bool(matched_by != "default"),
    );
    if !canonical_model.is_empty() {
        settings.insert(
            "codexResolvedCanonicalModel".to_string(),
            JsonValue::String(canonical_model.to_string()),
        );
    }
    if !upstream_model.is_empty() {
        settings.insert(
            "model".to_string(),
            JsonValue::String(upstream_model.to_string()),
        );
        settings.insert(
            CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.to_string(),
            JsonValue::String(upstream_model.to_string()),
        );
    }
    if plaintext_v2_collaboration {
        settings.insert(
            CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION.to_string(),
            JsonValue::Bool(true),
        );
    }

    let mut meta = materialized.meta.take().unwrap_or_default();
    if let Some(model) = compiled_model {
        settings.insert(
            "apiFormat".to_string(),
            JsonValue::String(model.api_format.clone()),
        );
        let mut capabilities = Map::new();
        if let Some(context_window) = model.capability_summary.context_window {
            capabilities.insert("contextWindow".to_string(), JsonValue::from(context_window));
        }
        if !model.capability_summary.input_modalities.is_empty() {
            capabilities.insert(
                "inputModalities".to_string(),
                JsonValue::from(model.capability_summary.input_modalities.clone()),
            );
        }
        if let Some(reasoning) = model.capability_summary.reasoning.clone() {
            capabilities.insert("reasoning".to_string(), reasoning.clone());
            if let Ok(capability) = serde_json::from_value(reasoning) {
                meta.codex_chat_reasoning =
                    Some(codex_chat_reasoning_config_from_capability(capability));
            }
        }
        if let Some(cache) = model.capability_summary.codex_cache.clone() {
            capabilities.insert("codexCache".to_string(), cache.clone());
            if let Ok(cache) = serde_json::from_value(cache) {
                meta.codex_cache = Some(normalize_codex_cache_config(cache));
            }
        }
        if !capabilities.is_empty() {
            settings.insert(
                "codexResolvedCapabilities".to_string(),
                JsonValue::Object(capabilities),
            );
        }
        meta.api_format = Some(model.api_format.clone());
    }

    auth.apply(&mut settings, &mut meta);
    materialized.settings_config = JsonValue::Object(settings);
    materialized.meta = Some(meta);

    // Keep the original visible model available to diagnostics even though the actual outbound
    // model is pinned by CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.
    if !request_model.is_empty() {
        materialized.settings_config["codexResolvedVisibleModel"] =
            JsonValue::String(request_model.to_string());
    }
    materialized
}

fn is_canonical_codex_official_provider(provider: &Provider) -> bool {
    provider.category.as_deref() == Some("official")
        && provider.id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
}

fn codex_official_auth_policy(
    provider: &Provider,
    legacy_fallback: Option<&CodexRouteAuthPolicy>,
) -> CodexRouteAuthPolicy {
    if let Some(config) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.codex_official_auth.as_ref())
    {
        let account_id = config
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|account_id| !account_id.is_empty())
            .map(ToString::to_string);
        return match config.mode {
            CodexOfficialAuthMode::DesktopCurrentLogin => CodexRouteAuthPolicy {
                source: CodexRouteAuthSource::NativeCodexAuth,
                account_id: None,
            },
            CodexOfficialAuthMode::ManagedOauth => CodexRouteAuthPolicy {
                source: CodexRouteAuthSource::ManagedCodexOauth,
                account_id,
            },
            CodexOfficialAuthMode::AccountPool => CodexRouteAuthPolicy {
                source: CodexRouteAuthSource::AccountPool,
                account_id: None,
            },
        };
    }

    legacy_fallback
        .filter(|policy| policy.source != CodexRouteAuthSource::ProviderConfig)
        .cloned()
        .unwrap_or(CodexRouteAuthPolicy {
            source: CodexRouteAuthSource::NativeCodexAuth,
            account_id: None,
        })
}

struct CodexV2RouteAuth {
    policy: CodexRouteAuthPolicy,
    reset_official_auth: bool,
}

impl CodexV2RouteAuth {
    fn new(target_provider: &Provider, route_policy: &CodexRouteAuthPolicy) -> Self {
        let reset_official_auth = is_canonical_codex_official_provider(target_provider);
        let policy = if reset_official_auth {
            codex_official_auth_policy(target_provider, Some(route_policy))
        } else {
            route_policy.clone()
        };
        Self {
            policy,
            reset_official_auth,
        }
    }

    fn apply(&self, settings: &mut Map<String, JsonValue>, meta: &mut ProviderMeta) {
        if self.reset_official_auth {
            reset_codex_official_auth_materialization(settings, meta);
        }
        apply_codex_v2_auth_policy(&self.policy, settings, meta);
    }
}

/// Resolve account-scoped capabilities with the same authentication owner as
/// the routed request, without changing the persisted target provider.
pub(crate) fn materialize_codex_v2_auth_context(
    target_provider: &Provider,
    route_policy: &CodexRouteAuthPolicy,
) -> Provider {
    let mut materialized = target_provider.clone();
    let mut settings = match std::mem::take(&mut materialized.settings_config) {
        JsonValue::Object(settings) => settings,
        _ => Map::new(),
    };
    let mut meta = materialized.meta.take().unwrap_or_default();
    CodexV2RouteAuth::new(target_provider, route_policy).apply(&mut settings, &mut meta);
    // Runtime routes also have request-local IDs. Keeping this clone distinct
    // prevents later canonical-provider materialization from replacing a
    // legacy route-owned account with the Desktop login.
    materialized.id = format!("{}::auth-context", target_provider.id);
    materialized.settings_config = JsonValue::Object(settings);
    materialized.meta = Some(meta);
    materialized
}

fn reset_codex_official_auth_materialization(
    settings: &mut Map<String, JsonValue>,
    meta: &mut ProviderMeta,
) {
    settings.remove(CODEX_NATIVE_AUTH_PASSTHROUGH);
    settings.remove(CODEX_ACCOUNT_POOL_ENABLED);
    meta.provider_type = None;
    meta.auth_binding = None;
}

/// Materialize the secret-free authentication choice owned by the canonical
/// `OpenAI Official` Provider. The optional fallback is read only for legacy
/// explicit official-auth routes; a legacy `provider_config` route means no
/// explicit choice and therefore falls back to the Desktop login.
pub fn materialize_codex_official_auth(
    provider: &Provider,
    legacy_fallback: Option<&CodexRouteAuthPolicy>,
) -> Provider {
    if !is_canonical_codex_official_provider(provider) {
        return provider.clone();
    }

    let policy = codex_official_auth_policy(provider, legacy_fallback);
    let mut materialized = provider.clone();
    let mut settings = match std::mem::take(&mut materialized.settings_config) {
        JsonValue::Object(settings) => settings,
        _ => Map::new(),
    };
    let mut meta = materialized.meta.take().unwrap_or_default();
    reset_codex_official_auth_materialization(&mut settings, &mut meta);
    apply_codex_v2_auth_policy(&policy, &mut settings, &mut meta);
    materialized.settings_config = JsonValue::Object(settings);
    materialized.meta = Some(meta);
    materialized
}

/// Keep the managed OAuth facade after an external route is materialized again
/// by the retry/forwarder layer.
pub fn apply_external_managed_codex_auth(mut provider: Provider) -> Provider {
    if let Some(settings) = provider.settings_config.as_object_mut() {
        settings.remove(CODEX_NATIVE_AUTH_PASSTHROUGH);
        settings.remove("codexExternalManagedAuth");
    }
    let meta = provider.meta.get_or_insert_with(ProviderMeta::default);
    meta.provider_type = Some("codex_oauth".to_string());
    provider
}

fn apply_codex_v2_auth_policy(
    policy: &CodexRouteAuthPolicy,
    settings: &mut Map<String, JsonValue>,
    meta: &mut ProviderMeta,
) {
    match policy.source {
        CodexRouteAuthSource::ProviderConfig => {}
        CodexRouteAuthSource::ManagedAccount => {
            remove_materialized_api_credentials(settings);
            meta.auth_binding = Some(AuthBinding {
                source: AuthBindingSource::ManagedAccount,
                auth_provider: None,
                account_id: policy.account_id.clone(),
            });
        }
        CodexRouteAuthSource::ManagedCodexOauth => {
            sanitize_materialized_managed_codex_oauth_settings(settings);
            settings.remove("auth");
            meta.provider_type = Some("codex_oauth".to_string());
            meta.auth_binding = Some(AuthBinding {
                source: AuthBindingSource::ManagedAccount,
                auth_provider: Some("codex_oauth".to_string()),
                account_id: policy.account_id.clone(),
            });
        }
        CodexRouteAuthSource::NativeCodexAuth => {
            remove_materialized_api_credentials(settings);
            settings.insert(
                CODEX_NATIVE_AUTH_PASSTHROUGH.to_string(),
                JsonValue::Bool(true),
            );
            meta.provider_type = None;
            meta.auth_binding = None;
        }
        CodexRouteAuthSource::AccountPool => {
            remove_materialized_api_credentials(settings);
            settings.insert(
                CODEX_ACCOUNT_POOL_ENABLED.to_string(),
                JsonValue::Bool(true),
            );
            meta.provider_type = None;
            meta.auth_binding = None;
        }
    }
}

fn remove_materialized_api_credentials(settings: &mut Map<String, JsonValue>) {
    settings.remove("auth");
    settings.remove("apiKey");
    settings.remove("api_key");
}

fn codex_v2_auth_owner(policy: &CodexRouteAuthPolicy) -> String {
    match policy.source {
        CodexRouteAuthSource::ProviderConfig => "provider_config",
        CodexRouteAuthSource::ManagedAccount => "managed_account",
        CodexRouteAuthSource::ManagedCodexOauth => "managed_codex_oauth",
        CodexRouteAuthSource::NativeCodexAuth => "native_codex_auth",
        CodexRouteAuthSource::AccountPool => "account_pool",
    }
    .to_string()
}

/// 解析 Codex router 的唯一命中 route。
///
/// MultiRouter 是按模型分流，不是跨模型的故障转移池：一个请求只可发送给它实际命中的
/// route。特别是 `gpt-*` 官方模型发生上游错误时，绝不能回退到 DeepSeek/Qwen 等路由，
/// 否则会改变用户选择的模型与认证边界。
pub fn resolve_codex_model_routed_providers(
    provider: &Provider,
    body: &JsonValue,
) -> Vec<Provider> {
    let request_model = body
        .get("model")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let Some(request_model) = request_model else {
        return Vec::new();
    };

    resolve_codex_route_candidates(provider, request_model)
        .into_iter()
        .next()
        .map(|route| vec![build_codex_routed_provider(provider, route, request_model)])
        .unwrap_or_default()
}

/// 返回 routed Codex provider 对应的真实持久 provider 身份。
pub fn codex_route_persistent_provider(provider: &Provider) -> (&str, &str) {
    let id = provider
        .settings_config
        .get(CODEX_ROUTER_PARENT_PROVIDER_ID)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(provider.id.as_str());
    let name = provider
        .settings_config
        .get(CODEX_ROUTER_PARENT_PROVIDER_NAME)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(provider.name.as_str());
    (id, name)
}

/// 返回 routed Codex provider 引用的真实目标 provider id。
pub fn codex_route_target_provider_id(provider: &Provider) -> Option<&str> {
    provider
        .settings_config
        .get(CODEX_RESOLVED_TARGET_PROVIDER_ID)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn restore_isolated_key_group_bindings(
    mut projected_catalog: JsonValue,
    target_settings: &JsonValue,
) -> JsonValue {
    let Some(target_rows) = crate::codex_multirouter::catalog::catalog_models(target_settings)
    else {
        return projected_catalog;
    };
    let bindings = target_rows
        .iter()
        .filter_map(|row| {
            let model = row.get("model").and_then(JsonValue::as_str)?.trim();
            let group_id = row
                .get("apiKeyGroupId")
                .or_else(|| row.get("api_key_group_id"))
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?;
            let generated = row
                .get("apiKeyGroupGenerated")
                .or_else(|| row.get("api_key_group_generated"))
                .and_then(JsonValue::as_bool)
                .unwrap_or(true);
            Some((model.to_string(), (group_id.to_string(), generated)))
        })
        .collect::<HashMap<_, _>>();
    let Some(rows) = projected_catalog
        .get_mut("models")
        .and_then(JsonValue::as_array_mut)
    else {
        return projected_catalog;
    };
    for row in rows {
        let Some(model) = row.get("model").and_then(JsonValue::as_str).map(str::trim) else {
            continue;
        };
        let Some((group_id, generated)) = bindings.get(model) else {
            continue;
        };
        if let Some(entry) = row.as_object_mut() {
            entry.insert(
                "apiKeyGroupId".to_string(),
                JsonValue::String(group_id.clone()),
            );
            entry.insert(
                "apiKeyGroupGenerated".to_string(),
                JsonValue::Bool(*generated),
            );
        }
    }
    projected_catalog
}

/// 用 route 命中的真实目标 provider 作为底座，生成本次请求的 effective provider。
///
/// route 引用已有供应商时，base_url、认证、apiFormat、reasoning 等转换配置都应该跟随
/// 该供应商；route 只叠加 request-local 的路由身份、匹配状态、能力声明和显式模型映射。
pub fn materialize_codex_routed_provider_from_target(
    route_provider: &Provider,
    target_provider: &Provider,
) -> Provider {
    let mut materialized = target_provider.clone();
    materialized.id = route_provider.id.clone();
    materialized.name = route_provider.name.clone();

    let mut settings = target_provider
        .settings_config
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);
    let route_settings = route_provider.settings_config.as_object();

    for key in [
        "codexResolvedRouteId",
        "codexResolvedRouteMatched",
        "codexResolvedCapabilities",
        CODEX_ROUTER_PARENT_PROVIDER_ID,
        CODEX_ROUTER_PARENT_PROVIDER_NAME,
        CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION,
        CODEX_RESOLVED_TARGET_PROVIDER_ID,
        CODEX_ACCOUNT_POOL_ENABLED,
        "apiFormat",
        "api_format",
    ] {
        if let Some(value) = route_settings
            .and_then(|settings| settings.get(key))
            .cloned()
        {
            settings.insert(key.to_string(), value);
        }
    }

    // The actual target owns platform identity even when a legacy route
    // wrapper carries a misleading name or stale target metadata.
    settings.insert(
        CODEX_RESOLVED_TARGET_PROVIDER_ID.to_string(),
        JsonValue::String(target_provider.id.clone()),
    );
    settings.insert(
        CODEX_RESOLVED_TARGET_PROVIDER_NAME.to_string(),
        JsonValue::String(target_provider.name.clone()),
    );

    // Preserve the route catalog only when the target has no usable catalog.
    // A target-owned catalog is the current source of truth for schema-v2
    // routes, including disabled and ambiguous rows that must remain visible
    // to request validation. The route catalog is still needed for legacy
    // wrappers whose target predates catalog persistence.
    if crate::codex_multirouter::catalog::read_catalog(&target_provider.settings_config).is_none() {
        if let Some(catalog) =
            crate::codex_multirouter::catalog::read_catalog(&route_provider.settings_config)
                .cloned()
        {
            settings.insert(
                "modelCatalog".to_string(),
                restore_isolated_key_group_bindings(catalog, &target_provider.settings_config),
            );
        }
    }

    if let Some(model_override) = route_settings
        .and_then(|settings| settings.get(CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE))
        .cloned()
    {
        settings.insert("model".to_string(), model_override.clone());
        settings.insert(
            CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.to_string(),
            model_override,
        );
    }

    let route_native_codex_auth = route_provider
        .settings_config
        .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
        .and_then(JsonValue::as_bool);
    // The built-in `codex-official` seed is the Desktop OAuth facade. Older
    // router plans serialized it as `provider_config` and omitted the native
    // marker, which incorrectly sent the request through the CCSM-managed
    // OAuth classifier. Preserve an explicit route choice, but recover the
    // native Desktop ownership for the empty built-in seed.
    let route_is_managed_codex_oauth = route_provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth");
    let route_account_pool = route_provider
        .settings_config
        .get(CODEX_ACCOUNT_POOL_ENABLED)
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let legacy_builtin_native = !route_is_managed_codex_oauth
        && !route_account_pool
        && is_codex_official_provider(target_provider)
        && target_provider
            .meta
            .as_ref()
            .and_then(|meta| meta.provider_type.as_deref())
            != Some("codex_oauth")
        && !provider_has_managed_codex_oauth_auth(target_provider);
    let native_codex_auth = if legacy_builtin_native {
        true
    } else {
        route_native_codex_auth.unwrap_or(false)
    };
    let account_pool = route_account_pool;
    let managed_codex_oauth = !native_codex_auth
        && !account_pool
        && should_treat_target_as_managed_codex_oauth(
            route_provider,
            target_provider,
            &materialized,
        );
    if managed_codex_oauth || native_codex_auth || account_pool {
        sanitize_materialized_managed_codex_oauth_settings(&mut settings);
    }
    if account_pool {
        settings.remove("auth");
        settings.remove("apiKey");
        settings.remove("api_key");
    }
    if native_codex_auth {
        settings.insert(
            CODEX_NATIVE_AUTH_PASSTHROUGH.to_string(),
            JsonValue::Bool(true),
        );
        settings.remove("auth");
    }

    materialized.settings_config = JsonValue::Object(settings);
    if account_pool {
        let meta = materialized.meta.get_or_insert_with(ProviderMeta::default);
        meta.provider_type = None;
        meta.api_format = Some("openai_responses".to_string());
        meta.auth_binding = None;
    } else if managed_codex_oauth {
        let meta = materialized.meta.get_or_insert_with(ProviderMeta::default);
        meta.provider_type = Some("codex_oauth".to_string());
    } else if native_codex_auth {
        let meta = materialized.meta.get_or_insert_with(ProviderMeta::default);
        meta.provider_type = None;
        meta.api_format = Some("openai_responses".to_string());
    } else if let Some(api_format) = route_provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
    {
        // route 是本次请求的显式协议来源，必须覆盖目标 provider 的陈旧元数据。
        let meta = materialized.meta.get_or_insert_with(ProviderMeta::default);
        meta.api_format = Some(api_format.to_string());
    }

    // Legacy request-local routes may still carry their old materialized marker.
    // Once the canonical target has Provider-owned state, that current state is
    // authoritative without rewriting the persisted Router.
    if is_canonical_codex_official_provider(target_provider)
        && target_provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_official_auth.as_ref())
            .is_some()
    {
        let policy = codex_official_auth_policy(target_provider, None);
        let mut settings = materialized
            .settings_config
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut meta = materialized.meta.clone().unwrap_or_default();
        reset_codex_official_auth_materialization(&mut settings, &mut meta);
        apply_codex_v2_auth_policy(&policy, &mut settings, &mut meta);
        materialized.settings_config = JsonValue::Object(settings);
        materialized.meta = Some(meta);
    }
    materialized
}

/// 为诊断/状态页构造某条 route 的真实 effective provider。
///
/// 这里复用运行态的 route 构造和 materialize 逻辑，让“配置判定”和真实转发链路
/// 保持同一口径，避免状态页自己猜协议。
pub fn build_codex_route_probe_provider(
    provider: &Provider,
    route: &JsonValue,
    target_provider: Option<&Provider>,
) -> Provider {
    let request_model = first_codex_route_model(route).unwrap_or("route-probe");
    let routed = build_codex_routed_provider(provider, route, request_model);
    if let Some(target_provider) = target_provider {
        materialize_codex_routed_provider_from_target(&routed, target_provider)
    } else {
        routed
    }
}

/// 判断 route 引用的旧版官方 Codex provider 是否实际应走托管 ChatGPT OAuth。
///
/// 早期 `codex-official` 只保存 `auth.auth_mode = "chatgpt"` 和 OAuth tokens，
/// 没有写 `meta.provider_type = "codex_oauth"`；异常恢复后还可能残留第三方
/// `base_url` / API key。MultiRouter 通过 `targetProviderId` 命中官方身份时必须
/// 先按 managed OAuth 物化，避免污染字段把官方 route 拉到第三方中转。只有没有官方
/// 身份证据的 provider 才用真实非本地 `base_url` 阻止 OAuth 兜底。
fn should_treat_target_as_managed_codex_oauth(
    route_provider: &Provider,
    target_provider: &Provider,
    materialized: &Provider,
) -> bool {
    if materialized
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth")
    {
        return true;
    }

    let route_target = codex_route_target_provider_id(route_provider).unwrap_or_default();
    if target_provider_looks_like_managed_codex_oauth(target_provider, route_target) {
        return true;
    }

    if provider_id_or_name_marks_official(target_provider, route_target)
        && provider_has_managed_codex_oauth_auth(route_provider)
    {
        return true;
    }

    if provider_has_non_proxy_codex_base_url(target_provider)
        || provider_has_non_proxy_codex_base_url(materialized)
    {
        return false;
    }

    false
}

/// 移除官方 OAuth 物化 provider 上可能来自旧 DB/接管备份的普通 API 字段。
///
/// 这些字段保留在持久 provider 里不会被改写；这里只清理 request-local effective
/// provider，避免后续诊断或兼容逻辑再次把 `codex-official` 当成第三方中转。
fn sanitize_materialized_managed_codex_oauth_settings(settings: &mut Map<String, JsonValue>) {
    for key in ["base_url", "baseURL", "baseUrl", "apiKey", "api_key"] {
        settings.remove(key);
    }
}

/// 检查 provider 是否有非本地接管代理的真实上游地址。
///
/// official provider 在切换/恢复异常后可能被污染成 `127.0.0.1:15721`；
/// 这种地址不能阻止托管 OAuth 兜底，否则 OpenAI route 会递归打回本地代理。
fn provider_has_non_proxy_codex_base_url(provider: &Provider) -> bool {
    provider_codex_base_url(provider)
        .as_deref()
        .is_some_and(|url| !codex_base_url_points_to_local_proxy(url))
}

fn provider_codex_base_url(provider: &Provider) -> Option<String> {
    provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .or_else(|| provider.settings_config.get("baseUrl"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|value| value.as_str())
                .and_then(extract_codex_base_url_from_toml)
        })
}

/// Resolves request-local reasoning projection from a verified Chat protocol
/// profile for the effective upstream target. A routed target first uses its
/// own exact profile, then inherits the standalone target Provider's profile
/// only when the model, endpoint, auth kind and credential fingerprints remain
/// identical. This lets existing Router installations follow a newly verified
/// Provider without requiring the user to save that Provider again.
pub(crate) fn resolve_codex_chat_reasoning_projection(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    db: &Database,
    now: i64,
) -> ReasoningProjection {
    let Some(target) = resolve_codex_chat_protocol_target(provider, public_model, upstream_model)
    else {
        return ReasoningProjection::None;
    };

    if let Ok(Some(manual_override)) = db.get_reasoning_manual_override(&target) {
        return manual_override.projection;
    }
    if provider.uses_manual_codex_protocol() {
        let Some(meta) = provider.meta.as_ref() else {
            return ReasoningProjection::None;
        };

        if let Some(projection) = meta.codex_reasoning_projection.as_deref() {
            return match projection.trim().to_ascii_lowercase().as_str() {
                "raw_reasoning_text" => ReasoningProjection::RawReasoningText,
                _ => ReasoningProjection::None,
            };
        }

        // A manual Chat provider may predate the explicit projection field.
        // If its declared upstream response format is reasoning_content, the
        // field is raw model text and is safe to project as raw reasoning.
        // Summary projection remains fail-closed because it requires observed
        // Responses protocol evidence, not a provider declaration alone.
        if meta
            .codex_chat_reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.output_format.as_deref())
            .is_some_and(|format| format.trim().eq_ignore_ascii_case("reasoning_content"))
        {
            return ReasoningProjection::RawReasoningText;
        }

        return ReasoningProjection::None;
    }

    resolve_route_or_equivalent_provider_profile(provider, &target, db, |record| {
        record.probe_version == PROBE_PROFILE_VERSION
            && record.expires_at >= now
            && record.result.readiness == ProbeReadiness::Verified
            && record.result.selected_transport == Some(TransportKind::OpenAiChat)
    })
    .map(|record| record.automatic_reasoning_projection(now))
    .unwrap_or(ReasoningProjection::None)
}

/// Resolves the reasoning shape of a native Responses upstream.
///
/// The Desktop adapter must not rewrite every successful Responses response:
/// a native provider may already emit summary events, or may not expose a
/// readable reasoning channel at all. A current, verified Responses probe
/// profile with a readable reasoning source remains the observed evidence for
/// the raw-text -> summary projection at the response edge, and a manual
/// declaration is honoured as written. Only when neither exists may the
/// maintained shape of a documented raw-only upstream fill the gap; every
/// other endpoint still fails closed.
pub(crate) fn resolve_codex_native_responses_reasoning_projection(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    db: &Database,
    now: i64,
) -> ReasoningProjection {
    let Some(target) = resolve_codex_protocol_target(
        provider,
        public_model,
        upstream_model,
        TransportKind::OpenAiResponses,
    ) else {
        // Without a probe target there is no stored evidence to consult; a
        // documented raw-only upstream still knows its own shape.
        return maintained_native_responses_reasoning_projection(provider)
            .unwrap_or(ReasoningProjection::None);
    };

    if let Ok(Some(manual_override)) = db.get_reasoning_manual_override(&target) {
        return manual_override.projection;
    }

    if provider.uses_manual_codex_protocol() {
        if let Some(projection) = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_reasoning_projection.as_deref())
        {
            return match projection.trim().to_ascii_lowercase().as_str() {
                "raw_reasoning_text" => ReasoningProjection::RawReasoningText,
                "reasoning_summary" => ReasoningProjection::ReasoningSummary,
                _ => ReasoningProjection::None,
            };
        }
        // A manual Responses provider may predate the explicit projection
        // field. Only a maintained upstream shape may fill that gap; an
        // unknown endpoint still fails closed.
        return maintained_native_responses_reasoning_projection(provider)
            .unwrap_or(ReasoningProjection::None);
    }

    resolve_route_or_equivalent_provider_profile(provider, &target, db, |record| {
        record.probe_version == PROBE_PROFILE_VERSION
            && record.expires_at >= now
            && record.result.readiness == ProbeReadiness::Verified
            && record.result.selected_transport == Some(TransportKind::OpenAiResponses)
    })
    .map(|record| record.automatic_reasoning_projection(now))
    .or_else(|| maintained_native_responses_reasoning_projection(provider))
    .unwrap_or(ReasoningProjection::None)
}

/// Whether this trusted local Codex request is rendered by the Desktop client.
/// Desktop currently only surfaces summary-backed reasoning items in the main
/// transcript, so CCSM may adapt third-party raw reasoning at the response edge.
pub(crate) fn is_codex_desktop_reasoning_client(
    headers: &http::HeaderMap,
    trusted_codex_client: bool,
) -> bool {
    trusted_codex_client
        && headers
            .get("originator")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("Codex Desktop"))
}

pub(crate) fn adapt_codex_reasoning_projection_for_desktop(
    projection: ReasoningProjection,
    desktop_client: bool,
) -> ReasoningProjection {
    if desktop_client && projection == ReasoningProjection::RawReasoningText {
        ReasoningProjection::ReasoningSummary
    } else {
        projection
    }
}

/// Maintained reasoning shape for native Responses upstreams whose documented
/// protocol exposes readable reasoning only as `reasoning_text` content.
///
/// Zhipu's Responses API (`bigmodel.cn` / `z.ai` under `/api/v1`) documents
/// `reasoning.effort` as its only reasoning parameter. It has no
/// `reasoning.summary` control and returns reasoning items with `content`
/// parts and an empty `summary`. Codex Desktop only renders summary-backed
/// reasoning, so without this shape a manual route never shows thinking even
/// though the upstream reports reasoning tokens. The response-edge adapter is
/// a no-op for items that already carry summary text, so an upstream that
/// starts emitting native summaries keeps working unchanged.
fn maintained_native_responses_reasoning_projection(
    provider: &Provider,
) -> Option<ReasoningProjection> {
    let base_url = provider_codex_base_url(provider)?;
    (zhipu_codex_endpoint_protocol(&base_url) == Some(CodexResponsesUpstreamProtocol::Responses))
        .then_some(ReasoningProjection::RawReasoningText)
}

/// History replay required when the Desktop adapter rewrites upstream raw
/// reasoning into summary-backed items.
///
/// Codex persists the mapped items with `summary` only. A raw-only upstream
/// expects its native `reasoning_text` content on replay, so the request edge
/// restores that shape through the existing reasoning-text history replay
/// instead of forwarding `native_only` summaries the upstream never produced.
/// Any declared or probe-verified replay mode other than the implicit native
/// default is left untouched.
pub(crate) fn resolve_codex_desktop_reasoning_history_replay(
    history_replay: HistoryReplay,
    desktop_client: bool,
    transport: TransportKind,
    projection: ReasoningProjection,
) -> HistoryReplay {
    if desktop_client
        && transport == TransportKind::OpenAiResponses
        && projection == ReasoningProjection::RawReasoningText
        && history_replay == HistoryReplay::NativeOnly
    {
        HistoryReplay::ResponsesReasoningTextContent
    } else {
        history_replay
    }
}

fn resolve_route_or_equivalent_provider_profile<F>(
    provider: &Provider,
    target: &ProbeTargetKey,
    db: &Database,
    accepts: F,
) -> Option<ProtocolCompatibilityRecord>
where
    F: Fn(&ProtocolCompatibilityRecord) -> bool,
{
    if let Some(record) = db
        .get_protocol_compatibility_result(target)
        .ok()
        .flatten()
        .filter(&accepts)
    {
        return Some(record);
    }

    let target_provider_id = provider
        .settings_config
        .get(CODEX_RESOLVED_TARGET_PROVIDER_ID)
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    target.route_id.as_ref()?;

    let mut standalone_target = target.clone();
    standalone_target.provider_id = target_provider_id.to_string();
    standalone_target.route_id = None;
    db.get_protocol_compatibility_result(&standalone_target)
        .ok()
        .flatten()
        .filter(accepts)
}

pub(crate) fn validate_codex_provider_api_capability(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    db: &Database,
    now: i64,
) -> Result<(), ProxyError> {
    let requested_canonical_model = provider
        .settings_config
        .get("codexResolvedCanonicalModel")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| public_model.trim());
    validate_codex_catalog_request_model(provider, public_model)?;
    if requested_canonical_model != public_model.trim() {
        validate_codex_catalog_request_model(provider, requested_canonical_model)?;
    }
    let model_identity = |model: &JsonValue| {
        ["model", "id", "slug"]
            .into_iter()
            .find_map(|field| model.get(field).and_then(JsonValue::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToString::to_string)
    };
    let model_upstream = |model: &JsonValue| {
        ["upstreamModel", "upstream_model"]
            .into_iter()
            .find_map(|field| model.get(field).and_then(JsonValue::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToString::to_string)
            .or_else(|| model_identity(model))
    };
    let model = match lookup_provider_catalog_model(provider, requested_canonical_model) {
        CatalogModelLookup::Found(model)
            if model_upstream(model).as_deref() == Some(upstream_model.trim()) =>
        {
            model
        }
        CatalogModelLookup::Ambiguous => return Ok(()),
        _ => match lookup_provider_catalog_model(provider, upstream_model) {
            CatalogModelLookup::Found(model)
                if model_upstream(model).as_deref() == Some(upstream_model.trim()) =>
            {
                model
            }
            _ => return Ok(()),
        },
    };
    let Some(canonical_model) = model_identity(model) else {
        return Ok(());
    };
    if (provider.uses_manual_codex_protocol() && !provider.has_codex_protocol_overrides())
        || !codex_model_follows_automatic_protocol(provider, &canonical_model)
        || provider_api_transport_declaration_for_model(provider, &canonical_model)
            != ProviderApiTransportDeclaration::Unsupported
    {
        return Ok(());
    }

    let transport = match explain_codex_responses_upstream_protocol(provider).protocol {
        CodexResponsesUpstreamProtocol::Responses => TransportKind::OpenAiResponses,
        CodexResponsesUpstreamProtocol::Chat => TransportKind::OpenAiChat,
        CodexResponsesUpstreamProtocol::Messages | CodexResponsesUpstreamProtocol::Anthropic => {
            return Ok(());
        }
    };
    // Route aliases may have their own exact profile, or inherit proof for the
    // canonical target only when the complete request and credential keys match.
    for model in [public_model, &canonical_model] {
        let Some(target) =
            resolve_codex_protocol_target(provider, model, upstream_model, transport)
        else {
            continue;
        };
        if resolve_route_or_equivalent_provider_profile(provider, &target, db, |record| {
            record.probe_version == PROBE_PROFILE_VERSION
                && record.expires_at >= now
                && record.result.readiness == ProbeReadiness::Verified
                && record.result.selected_transport == Some(transport)
        })
        .is_some()
        {
            return Ok(());
        }
    }

    Err(ProxyError::ConfigError(format!(
        "Codex model `{canonical_model}` is declared unsupported by the current provider API; select an explicit protocol override or verify this target before routing requests"
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodexRequestCompatibility {
    pub tool_schema_dialect: ToolSchemaDialect,
    pub history_replay: HistoryReplay,
}

pub(crate) fn resolve_codex_request_compatibility(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    transport: TransportKind,
    db: &Database,
    now: i64,
    policy: Option<&super::codex_request::CodexThirdPartyRequestPolicy>,
) -> CodexRequestCompatibility {
    let base_url = provider_codex_base_url(provider);
    let endpoint_is_moonshot = base_url.as_deref().is_some_and(
        super::transform_codex_chat_moonshot_schema::upstream_requires_ref_sibling_all_of,
    );
    let mut compatibility = endpoint_request_compatibility(provider, transport);

    if !provider.uses_manual_codex_protocol()
        && !public_model.trim().is_empty()
        && !upstream_model.trim().is_empty()
    {
        let candidate = match policy {
            Some(policy) => codex_probe_candidate_with_policy(
                provider,
                public_model,
                upstream_model,
                transport,
                policy.clone(),
            ),
            None => {
                compile_provider_probe_candidate_for_request(provider, public_model, upstream_model)
            }
        };
        if let Ok(candidate) = candidate {
            if let Ok(target) = candidate.target_key(transport) {
                if let Some(record) =
                    resolve_route_or_equivalent_provider_profile(provider, &target, db, |record| {
                        record.probe_version == PROBE_PROFILE_VERSION
                            && record.expires_at >= now
                            && record.result.readiness == ProbeReadiness::Verified
                            && record.result.selected_transport == Some(transport)
                    })
                {
                    if let Some(branch) = record
                        .result
                        .branches
                        .iter()
                        .find(|branch| branch.assessment.transport == transport)
                    {
                        if branch.assessment.forced_tool == ProbeStageStatus::Passed
                            && branch.assessment.continuation == ProbeStageStatus::Passed
                            && should_inherit_probe_tool_schema(branch, endpoint_is_moonshot)
                        {
                            compatibility.tool_schema_dialect = branch.tool_schema_dialect;
                        }
                        if branch.assessment.continuation == ProbeStageStatus::Passed {
                            compatibility.history_replay = branch.history_replay;
                        }
                    }
                }
            }
        }
    }

    let mut canonical_history_override = None;
    if provider.uses_manual_codex_protocol() {
        if let Some(dialect) = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_tool_schema_dialect.as_deref())
            .and_then(parse_tool_schema_dialect)
        {
            compatibility.tool_schema_dialect = dialect;
        }
        canonical_history_override = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.codex_history_replay.as_deref())
            .and_then(parse_history_replay);
        if let Some(history_replay) = canonical_history_override {
            compatibility.history_replay = history_replay;
        }
    }

    if canonical_history_override.is_none() && transport == TransportKind::OpenAiResponses {
        if let Some(history_replay) = legacy_reasoning_content_history_replay(provider) {
            compatibility.history_replay = history_replay;
        }
    }

    if transport == TransportKind::OpenAiResponses
        && policy
            .map(super::codex_request::CodexThirdPartyRequestPolicy::canonical_base_url)
            .or(base_url.as_deref())
            .is_some_and(super::codex_request::is_deepseek_api_url)
    {
        compatibility.history_replay = HistoryReplay::ResponsesReasoningTextContent;
    }

    compatibility
}

fn should_inherit_probe_tool_schema(
    branch: &crate::protocol_compatibility::TransportBranchResult,
    endpoint_is_moonshot: bool,
) -> bool {
    // MFJS is only inherited for Moonshot / Kimi endpoints with rejection
    // evidence. Older probe profiles may carry a MoonshotMfjs dialect with
    // weaker evidence (e.g. a missing valid tool call) for other
    // upstreams; inheriting those re-introduces the #87/#101 fail-closed
    // 422 regressions on non-Moonshot routes.
    match branch.tool_schema_dialect {
        ToolSchemaDialect::OpenAi => true,
        ToolSchemaDialect::MoonshotMfjs => {
            endpoint_is_moonshot
                && matches!(
                    branch.tool_schema_evidence,
                    ToolSchemaEvidence::ExplicitRejection | ToolSchemaEvidence::AmbiguousRejection
                )
        }
    }
}

fn compile_provider_probe_candidate_for_request(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
) -> Result<ProbeCandidate, String> {
    let model = resolve_codex_upstream_model(provider, Some(public_model));
    let upstream_model = model.as_deref().unwrap_or(upstream_model);
    let policy = super::codex_request::CodexThirdPartyRequestPolicy::compile_for_protocol_lookup(
        provider,
        public_model,
        upstream_model,
    )
    .map_err(|error| error.to_string())?;
    let transport = if codex_provider_uses_chat_completions(provider) {
        TransportKind::OpenAiChat
    } else {
        TransportKind::OpenAiResponses
    };
    codex_probe_candidate_with_policy(provider, public_model, upstream_model, transport, policy)
}

fn codex_probe_candidate_with_policy(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    transport: TransportKind,
    policy: super::codex_request::CodexThirdPartyRequestPolicy,
) -> Result<ProbeCandidate, String> {
    let (provider_id, _) = codex_route_persistent_provider(provider);
    let route_id = provider.settings_config["codexResolvedRouteId"].as_str();
    ProbeCandidate::from_request_policy(
        Some(provider_id),
        route_id,
        public_model,
        upstream_model,
        transport,
        policy,
    )
    .map_err(|error| error.to_string())
}

fn endpoint_request_compatibility(
    provider: &Provider,
    transport: TransportKind,
) -> CodexRequestCompatibility {
    let base_url = provider_codex_base_url(provider);
    let is_moonshot = base_url.as_deref().is_some_and(
        super::transform_codex_chat_moonshot_schema::upstream_requires_ref_sibling_all_of,
    );
    let tool_schema_dialect = if is_moonshot {
        ToolSchemaDialect::MoonshotMfjs
    } else {
        ToolSchemaDialect::OpenAi
    };
    let history_replay = match transport {
        TransportKind::OpenAiChat if is_moonshot => HistoryReplay::Omit,
        TransportKind::OpenAiChat => HistoryReplay::ChatReasoningContent,
        TransportKind::OpenAiResponses => HistoryReplay::NativeOnly,
    };
    CodexRequestCompatibility {
        tool_schema_dialect,
        history_replay,
    }
}

fn parse_tool_schema_dialect(value: &str) -> Option<ToolSchemaDialect> {
    match value.trim().to_ascii_lowercase().as_str() {
        "openai" | "open_ai" => Some(ToolSchemaDialect::OpenAi),
        "moonshot_mfjs" | "mfjs" => Some(ToolSchemaDialect::MoonshotMfjs),
        _ => None,
    }
}

fn parse_history_replay(value: &str) -> Option<HistoryReplay> {
    match value.trim().to_ascii_lowercase().as_str() {
        "chat_reasoning_content" => Some(HistoryReplay::ChatReasoningContent),
        "responses_reasoning_text_content" | "reasoning_text_content" => {
            Some(HistoryReplay::ResponsesReasoningTextContent)
        }
        "responses_reasoning_summary_only" | "reasoning_summary_only" => {
            Some(HistoryReplay::ResponsesReasoningSummaryOnly)
        }
        "omit" => Some(HistoryReplay::Omit),
        "native_only" | "native" => Some(HistoryReplay::NativeOnly),
        _ => None,
    }
}

fn legacy_reasoning_content_history_replay(provider: &Provider) -> Option<HistoryReplay> {
    let value = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.reasoning_content_mode.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("reasoningContentMode")
                .or_else(|| provider.settings_config.get("reasoning_content_mode"))
                .and_then(JsonValue::as_str)
        })?;

    match value.trim().to_ascii_lowercase().as_str() {
        "inject" | "inject_content" | "inject-content" | "deepseek" => {
            Some(HistoryReplay::ResponsesReasoningTextContent)
        }
        _ => Some(HistoryReplay::ResponsesReasoningSummaryOnly),
    }
}

/// Compatibility resolver for callers that still name the legacy reasoning
/// policy directly. Request transformation remains owned by `HistoryReplay`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningContentMode {
    Passthrough,
    InjectContent,
}

impl ReasoningContentMode {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passthrough => "passthrough",
            Self::InjectContent => "inject_content",
        }
    }
}

#[allow(dead_code)]
pub fn resolve_reasoning_content_mode(provider: &Provider) -> ReasoningContentMode {
    let configured = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.reasoning_content_mode.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("reasoningContentMode")
                .or_else(|| provider.settings_config.get("reasoning_content_mode"))
                .and_then(JsonValue::as_str)
        });
    if let Some(value) = configured {
        return match value.trim().to_ascii_lowercase().as_str() {
            "inject" | "inject_content" | "inject-content" | "deepseek" => {
                ReasoningContentMode::InjectContent
            }
            _ => ReasoningContentMode::Passthrough,
        };
    }
    if provider_codex_base_url(provider)
        .is_some_and(|base_url| base_url.to_ascii_lowercase().contains("api.deepseek.com"))
    {
        return ReasoningContentMode::InjectContent;
    }
    ReasoningContentMode::Passthrough
}

pub(crate) fn resolve_codex_chat_protocol_target(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
) -> Option<ProbeTargetKey> {
    resolve_codex_protocol_target(
        provider,
        public_model,
        upstream_model,
        TransportKind::OpenAiChat,
    )
}

fn resolve_codex_protocol_target(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    transport: TransportKind,
) -> Option<ProbeTargetKey> {
    if public_model.trim().is_empty() || upstream_model.trim().is_empty() {
        return None;
    }
    compile_provider_probe_candidate_for_request(provider, public_model, upstream_model)
        .ok()?
        .target_key(transport)
        .ok()
}

pub(crate) fn apply_detected_codex_transport_to_effective_provider(
    provider: &mut Provider,
    public_model: &str,
    upstream_model: &str,
    db: &Database,
    now: i64,
) -> bool {
    let transport = match resolve_legacy_codex_transport(
        provider,
        public_model,
        upstream_model,
        db,
        now,
    ) {
        LegacyCodexTransportResolution::Selected(transport) => transport,
        LegacyCodexTransportResolution::MigrationRequired => {
            log::warn!(
                "codex_provider_set_legacy_migration_required provider={} public_model={} upstream_model={} reason=no_current_verified_profile",
                provider.id,
                public_model,
                upstream_model
            );
            return false;
        }
        LegacyCodexTransportResolution::NotApplicable => return false,
    };
    provider
        .meta
        .get_or_insert_with(ProviderMeta::default)
        .api_format = Some(
        match transport {
            TransportKind::OpenAiChat => "openai_chat",
            TransportKind::OpenAiResponses => "openai_responses",
        }
        .to_string(),
    );
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyCodexTransportResolution {
    NotApplicable,
    Selected(TransportKind),
    MigrationRequired,
}

pub(crate) fn resolve_legacy_codex_transport(
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    db: &Database,
    now: i64,
) -> LegacyCodexTransportResolution {
    if provider.uses_manual_codex_protocol()
        || !codex_provider_has_legacy_mixed_model_transports(provider)
        || public_model.trim().is_empty()
        || upstream_model.trim().is_empty()
    {
        return LegacyCodexTransportResolution::NotApplicable;
    }
    let Ok(candidate) =
        compile_provider_probe_candidate_for_request(provider, public_model, upstream_model)
    else {
        return LegacyCodexTransportResolution::MigrationRequired;
    };
    let mut selected: Option<(i64, TransportKind)> = None;
    for transport in [TransportKind::OpenAiResponses, TransportKind::OpenAiChat] {
        let Ok(target) = candidate.target_key(transport) else {
            continue;
        };
        let Some(record) =
            resolve_route_or_equivalent_provider_profile(provider, &target, db, |record| {
                record.probe_version == PROBE_PROFILE_VERSION
                    && record.expires_at >= now
                    && record.result.readiness == ProbeReadiness::Verified
                    && record.result.selected_transport == Some(transport)
            })
        else {
            continue;
        };
        if selected
            .as_ref()
            .is_none_or(|(tested_at, _)| record.tested_at > *tested_at)
        {
            selected = Some((record.tested_at, transport));
        }
    }
    let Some((_, transport)) = selected else {
        return LegacyCodexTransportResolution::MigrationRequired;
    };
    LegacyCodexTransportResolution::Selected(transport)
}

/// Request-time transport selection is a migration bridge for historical Providers that stored
/// contradictory per-model protocols in one record. Normalized single-protocol Providers and
/// generated Provider Set leaves always use their persisted top-level protocol.
pub(crate) fn codex_provider_has_legacy_mixed_model_transports(provider: &Provider) -> bool {
    if provider.uses_manual_codex_protocol()
        || provider.settings_config.get("codexProtocolSet").is_some()
        || provider
            .settings_config
            .get(CODEX_ROUTER_PARENT_PROVIDER_ID)
            .and_then(JsonValue::as_str)
            .is_some_and(|provider_id| !provider_id.trim().is_empty())
        || provider
            .settings_config
            .pointer("/codexRouting/schemaVersion")
            .and_then(JsonValue::as_u64)
            == Some(2)
    {
        return false;
    }
    let Some(models) = provider_catalog_models(provider) else {
        return false;
    };
    let mut has_responses = false;
    let mut has_chat = false;
    for model in models.iter().filter(|model| {
        model
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true)
    }) {
        let Some(api_format) = model
            .get("apiFormat")
            .or_else(|| model.get("api_format"))
            .and_then(JsonValue::as_str)
        else {
            continue;
        };
        let normalized = api_format.trim().to_ascii_lowercase();
        if is_chat_wire_api(&normalized) {
            has_chat = true;
        } else if matches!(
            normalized.as_str(),
            "responses" | "response" | "openai_responses" | "openai-responses"
        ) {
            has_responses = true;
        }
        if has_responses && has_chat {
            return true;
        }
    }
    false
}

fn codex_base_url_points_to_local_proxy(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("://127.0.0.1:15721")
        || lower.contains("://localhost:15721")
        || lower.contains("://[::1]:15721")
}

/// 识别旧版官方 Codex OAuth provider，不依赖新版 meta 字段是否已回填。
fn target_provider_looks_like_managed_codex_oauth(
    provider: &Provider,
    route_target_provider_id: &str,
) -> bool {
    if provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth")
    {
        return true;
    }

    if provider_is_empty_codex_official_seed(provider, route_target_provider_id) {
        return true;
    }

    provider_has_managed_codex_oauth_auth(provider)
        && provider_id_or_name_marks_official(provider, route_target_provider_id)
}

/// 判断 provider 是否是旧版空 official seed。
///
/// 旧版备份 provider 可能只作为“使用 CCSwitchMulti 托管 OAuth”的占位记录存在，
/// 真实 refresh/access token 保存在 `CodexOAuthManager`。内置 `codex-official`
/// 由 [`provider_uses_native_codex_auth`] 优先识别为 Desktop 当前登录态；该兼容
/// 推断只在其余调用链中处理旧备份或显式路由物化。
fn provider_is_empty_codex_official_seed(
    provider: &Provider,
    route_target_provider_id: &str,
) -> bool {
    provider.category.as_deref() == Some("official")
        && provider_id_or_name_marks_official(provider, route_target_provider_id)
}

fn provider_has_managed_codex_oauth_auth(provider: &Provider) -> bool {
    let auth = provider.settings_config.get("auth");
    let has_chatgpt_auth_mode = auth
        .and_then(|auth| auth.get("auth_mode"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("chatgpt"));
    let has_oauth_tokens = auth
        .and_then(|auth| auth.get("tokens"))
        .and_then(|tokens| {
            tokens
                .get("access_token")
                .or_else(|| tokens.get("refresh_token"))
                .and_then(|value| value.as_str())
        })
        .map(str::trim)
        .is_some_and(|token| !token.is_empty());

    has_chatgpt_auth_mode || has_oauth_tokens
}

fn provider_id_or_name_marks_official(provider: &Provider, route_target_provider_id: &str) -> bool {
    let id_or_name_marks_official = [
        provider.id.as_str(),
        provider.name.as_str(),
        route_target_provider_id,
    ]
    .into_iter()
    .map(str::to_ascii_lowercase)
    .any(|value| value.contains("codex-official") || value.contains("openai official"));

    id_or_name_marks_official
}

/// 从新旧配置中挑出本次请求的 route 候选；匹配 route 在前，fallback route 在后。
fn resolve_codex_route_candidates<'a>(
    provider: &'a Provider,
    request_model: &str,
) -> Vec<&'a JsonValue> {
    if let Some(routing) = provider.settings_config.get("codexRouting") {
        let routes = routing
            .as_array()
            .or_else(|| routing.get("routes").and_then(|value| value.as_array()));
        let Some(routes) = routes else {
            return Vec::new();
        };
        let Some(primary) =
            resolve_codex_primary_route_from_settings(&provider.settings_config, request_model)
        else {
            return Vec::new();
        };
        let mut selected = vec![primary];

        let primary_id = selected
            .first()
            .and_then(|route| route.get("id"))
            .and_then(|value| value.as_str())
            .map(|id| id.to_ascii_lowercase());
        selected.extend(routes.iter().filter(|route| {
            if !codex_route_is_enabled(route) {
                return false;
            }
            let route_id = route
                .get("id")
                .and_then(|value| value.as_str())
                .map(|id| id.to_ascii_lowercase());
            route_id != primary_id
        }));

        return selected;
    }

    resolve_codex_route(provider, request_model)
        .into_iter()
        .collect()
}

/// 判断当前 effective Codex provider 是否声明为 text-only 输入。
///
/// 该信息由 route resolver 写入 `codexResolvedCapabilities`，供 Responses -> Chat 转换
/// 在生成 OpenAI Chat `messages` 时决定是否把图片块降级成文本占位。
pub fn codex_provider_text_only_input(provider: &Provider) -> Option<bool> {
    let capabilities = provider.settings_config.get("codexResolvedCapabilities")?;
    if let Some(text_only) = capabilities
        .get("textOnly")
        .or_else(|| capabilities.get("text_only"))
        .and_then(|value| value.as_bool())
    {
        return Some(text_only);
    }

    capabilities
        .get("inputModalities")
        .or_else(|| capabilities.get("input_modalities"))
        .and_then(|value| value.as_array())
        .map(|modalities| {
            !modalities
                .iter()
                .filter_map(|value| value.as_str())
                .any(|modality| modality.eq_ignore_ascii_case("image"))
        })
}

/// 从新旧配置中挑出本次请求应该使用的 route。
///
/// 新配置允许显式关闭路由；旧配置没有开关语义，只要数组存在就按旧规则匹配。
fn resolve_codex_route<'a>(provider: &'a Provider, request_model: &str) -> Option<&'a JsonValue> {
    resolve_codex_route_from_settings(&provider.settings_config, request_model)
}

/// Resolve an exact or prefix route without applying any implicit fallback.
fn resolve_codex_route_from_settings<'a>(
    settings: &'a JsonValue,
    request_model: &str,
) -> Option<&'a JsonValue> {
    if let Some(routing) = settings.get("codexRouting") {
        if let Some(routes) = routing.as_array() {
            return find_codex_route_by_match_priority(routes, request_model);
        }

        if routing
            .get("enabled")
            .and_then(|value| value.as_bool())
            .is_some_and(|enabled| !enabled)
        {
            return None;
        }

        let routes = routing.get("routes").and_then(|value| value.as_array())?;
        if let Some(route) = find_codex_route_by_match_priority(routes, request_model) {
            return Some(route);
        }
        return None;
    }

    settings
        .get("codexModelRoutes")
        .or_else(|| settings.get("modelRoutes"))
        .and_then(|value| value.as_array())
        .and_then(|routes| {
            routes
                .iter()
                .find(|route| codex_route_has_exact_model_match(route, request_model))
                .or_else(|| {
                    routes
                        .iter()
                        .find(|route| codex_route_has_prefix_model_match(route, request_model))
                })
        })
}

/// Resolve the route runtime will actually try. Unmatched models fail closed.
pub(crate) fn resolve_codex_primary_route_from_settings<'a>(
    settings: &'a JsonValue,
    request_model: &str,
) -> Option<&'a JsonValue> {
    resolve_codex_route_from_settings(settings, request_model)
}

/// 判断 route 是否启用；字段缺省时按启用处理，减少手写配置的必填项。
fn codex_route_is_enabled(route: &JsonValue) -> bool {
    route
        .get("enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// 按全局优先级查找 route：所有精确模型匹配优先于任何前缀匹配。
///
/// 这避免官方 `gpt-` 前缀 route 排在前面时，抢走后面聚合平台显式声明的
/// `gpt-5.5-pro`、`gpt-5.5-relay` 等精确模型。
fn find_codex_route_by_match_priority<'a>(
    routes: &'a [JsonValue],
    request_model: &str,
) -> Option<&'a JsonValue> {
    let exact_matches = routes
        .iter()
        .filter(|route| {
            codex_route_is_enabled(route) && codex_route_has_exact_model_match(route, request_model)
        })
        .collect::<Vec<_>>();
    if exact_matches.len() > 1 {
        let route_ids = exact_matches
            .iter()
            .filter_map(|route| route.get("id").and_then(|value| value.as_str()))
            .collect::<Vec<_>>();
        log::warn!(
            "[Codex MultiRouter] ambiguous exact route match for model `{}`; route_ids={:?}; using the first enabled route by order. Save or refresh the plan to generate unique visible model aliases.",
            request_model,
            route_ids
        );
    }
    exact_matches.into_iter().next().or_else(|| {
        routes.iter().find(|route| {
            codex_route_is_enabled(route)
                && codex_route_has_prefix_model_match(route, request_model)
                && codex_route_prefix_allows_model(route, request_model)
        })
    })
}

/// `include` is a strict allowlist. A coarse prefix may only extend a `mode=all`
/// route or a legacy route without a model selection declaration.
fn codex_route_prefix_allows_model(route: &JsonValue, request_model: &str) -> bool {
    let Some(models) = route
        .pointer("/modelSelection/models")
        .and_then(JsonValue::as_array)
    else {
        return true;
    };
    models
        .iter()
        .filter_map(JsonValue::as_str)
        .any(|model| model.trim().eq_ignore_ascii_case(request_model))
}

/// 判断单条 Codex route 是否匹配请求模型。
///
/// V2 schema 使用 `modelSelection` / `matchPrefixes`；旧 schema 使用 `match.models` /
/// `match.prefixes` 或顶层 `models` / `modelPrefixes`。所有字段都按大小写不敏感处理，
/// 避免 UI 显示大小写差异导致误路由。
pub(crate) fn codex_route_matches_model(route: &JsonValue, request_model: &str) -> bool {
    codex_route_has_exact_model_match(route, request_model)
        || (codex_route_has_prefix_model_match(route, request_model)
            && codex_route_prefix_allows_model(route, request_model))
}

/// 判断 route 是否精确声明了请求模型。
fn codex_route_has_exact_model_match(route: &JsonValue, request_model: &str) -> bool {
    let match_config = route.get("match").unwrap_or(route);

    match_config
        .get("models")
        .or_else(|| route.get("models"))
        // V2 `include` selection is an exact-model declaration. Raw settings
        // consumers still need it while a live V2 plan is being compiled.
        .or_else(|| route.pointer("/modelSelection/models"))
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|model| model.as_str())
        .any(|model| model.trim().eq_ignore_ascii_case(request_model))
}

/// 判断 route 是否通过模型前缀匹配请求模型。
fn codex_route_has_prefix_model_match(route: &JsonValue, request_model: &str) -> bool {
    let request_model_lower = request_model.to_ascii_lowercase();

    let match_config = route.get("match").unwrap_or(route);

    match_config
        .get("prefixes")
        .or_else(|| match_config.get("matchPrefixes"))
        .or_else(|| match_config.get("match_prefixes"))
        .or_else(|| match_config.get("modelPrefixes"))
        .or_else(|| match_config.get("model_prefixes"))
        .or_else(|| route.get("matchPrefixes"))
        .or_else(|| route.get("match_prefixes"))
        .or_else(|| route.get("modelPrefixes"))
        .or_else(|| route.get("model_prefixes"))
        .and_then(|prefixes| prefixes.as_array())
        .into_iter()
        .flatten()
        .filter_map(|prefix| prefix.as_str())
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty())
        .any(|prefix| request_model_lower.starts_with(&prefix.to_ascii_lowercase()))
}

/// 从 route 配置构造本次请求实际使用的 provider。
///
/// 保留原 provider 的 `modelCatalog` 等 UI 元数据，只覆盖上游连接必需字段。这样 Chat
/// 转换时仍能识别下拉框中的模型，避免把 `deepseek-v4-flash` 覆盖回 provider 默认模型。
fn build_codex_routed_provider(
    provider: &Provider,
    route: &JsonValue,
    request_model: &str,
) -> Provider {
    let mut routed = provider.clone();
    let upstream = route.get("upstream").unwrap_or(route);

    let route_id = route
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(request_model);
    routed.id = format!("{}::route::{}", provider.id, route_id);

    if let Some(name) = route
        .get("label")
        .or_else(|| route.get("name"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        routed.name = name.to_string();
    }

    let mut settings = provider
        .settings_config
        .as_object()
        .cloned()
        .unwrap_or_else(Map::new);
    if codex_multirouter_needs_plaintext_v2_collaboration(provider) {
        settings.insert(
            CODEX_ROUTER_PLAINTEXT_V2_COLLABORATION.to_string(),
            JsonValue::Bool(true),
        );
    }
    if let Some(base_url) = upstream
        .get("baseUrl")
        .or_else(|| upstream.get("base_url"))
        .or_else(|| route.get("baseUrl"))
        .or_else(|| route.get("baseURL"))
        .or_else(|| route.get("base_url"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        settings.insert(
            "base_url".to_string(),
            JsonValue::String(base_url.to_string()),
        );
    }

    let explicit_upstream_model = explicit_codex_route_model_override(route, request_model);
    let upstream_model = explicit_upstream_model
        .or_else(|| first_codex_route_model(route))
        .unwrap_or(request_model);
    settings.insert(
        "model".to_string(),
        JsonValue::String(upstream_model.to_string()),
    );
    if explicit_upstream_model.is_some() {
        settings.insert(
            CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.to_string(),
            JsonValue::String(upstream_model.to_string()),
        );
    }

    if codex_route_uses_managed_codex_oauth(upstream, route)
        || codex_route_uses_account_pool(upstream, route)
    {
        // 托管 Codex OAuth route 不能继承外层 provider 的 Bearer key，否则会覆盖 managed account 注入链路。
        settings.remove("auth");
        settings.remove("apiKey");
        settings.remove("api_key");
    }
    apply_codex_route_auth(upstream, route, &mut settings);

    if let Some(wire_api) = codex_route_api_format(upstream, route) {
        settings.insert(
            "apiFormat".to_string(),
            JsonValue::String(wire_api.to_string()),
        );
    }
    if let Some(capabilities) = route.get("capabilities").cloned() {
        settings.insert("codexResolvedCapabilities".to_string(), capabilities);
    }
    settings.insert(
        "codexResolvedRouteId".to_string(),
        JsonValue::String(route_id.to_string()),
    );
    if let Some(target_provider_id) = codex_route_target_provider_id_from_route(route) {
        settings.insert(
            CODEX_RESOLVED_TARGET_PROVIDER_ID.to_string(),
            JsonValue::String(target_provider_id.to_string()),
        );
    }
    settings.insert(
        CODEX_ROUTER_PARENT_PROVIDER_ID.to_string(),
        JsonValue::String(provider.id.clone()),
    );
    settings.insert(
        CODEX_ROUTER_PARENT_PROVIDER_NAME.to_string(),
        JsonValue::String(provider.name.clone()),
    );
    settings.insert(
        "codexResolvedRouteMatched".to_string(),
        JsonValue::Bool(codex_route_matches_model(route, request_model)),
    );

    routed.settings_config = JsonValue::Object(settings);

    let mut meta = routed.meta.clone().unwrap_or_default();
    if let Some(wire_api) = codex_route_api_format(upstream, route) {
        meta.api_format = Some(wire_api.to_string());
    }
    if codex_route_uses_managed_codex_oauth(upstream, route) {
        meta.provider_type = Some("codex_oauth".to_string());
    } else if codex_route_uses_account_pool(upstream, route) {
        meta.provider_type = None;
        meta.api_format = Some("openai_responses".to_string());
        meta.auth_binding = None;
    } else if let Some(provider_type) = upstream
        .get("providerType")
        .or_else(|| upstream.get("provider_type"))
        .or_else(|| route.get("providerType"))
        .or_else(|| route.get("provider_type"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|provider_type| !provider_type.is_empty())
    {
        meta.provider_type = Some(provider_type.to_string());
    }
    if let Some(auth_binding) = codex_route_auth_binding(upstream, route) {
        meta.auth_binding = Some(auth_binding);
    } else if let Some(auth_binding) = upstream
        .get("authBinding")
        .or_else(|| upstream.get("auth_binding"))
        .or_else(|| route.get("authBinding"))
    {
        if let Ok(binding) = serde_json::from_value(auth_binding.clone()) {
            meta.auth_binding = Some(binding);
        }
    }
    if let Some(reasoning_config) = codex_route_chat_reasoning_config(upstream, route) {
        meta.codex_chat_reasoning = Some(reasoning_config);
    }
    if let Some(cache_config) = codex_route_cache_config(upstream, route) {
        meta.codex_cache = Some(cache_config);
    }
    routed.meta = Some(meta);

    routed
}

/// 从 route 中读取显式声明的目标 provider id。
pub(crate) fn codex_route_target_provider_id_from_route(route: &JsonValue) -> Option<&str> {
    let upstream = route.get("upstream").unwrap_or(route);
    [
        upstream.get("targetProviderId"),
        upstream.get("target_provider_id"),
        upstream.get("providerId"),
        upstream.get("provider_id"),
        upstream.get("upstreamProviderId"),
        upstream.get("upstream_provider_id"),
        upstream.get("provider"),
        route.get("targetProviderId"),
        route.get("target_provider_id"),
        route.get("providerId"),
        route.get("provider_id"),
        route.get("upstreamProviderId"),
        route.get("upstream_provider_id"),
        route.get("provider"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|value| value.as_str())
    .map(str::trim)
    .find(|value| !value.is_empty())
}

/// Remove the legacy Router-owned copies of OpenAI Official authentication.
///
/// The canonical Provider is the only persistent owner after migration. This
/// helper is shared by explicit migration and Provider-save transactions so a
/// conflict resolution cannot commit the new choice while leaving stale route
/// policies behind.
pub(crate) fn strip_legacy_codex_official_auth(router: &mut Provider) -> bool {
    let Some(routing) = router
        .settings_config
        .get_mut("codexRouting")
        .and_then(JsonValue::as_object_mut)
    else {
        return false;
    };
    let targets_official = |route: &JsonValue| {
        codex_route_target_provider_id_from_route(route)
            == Some(crate::database::CODEX_OFFICIAL_PROVIDER_ID)
    };
    let has_official_route = routing
        .get("routes")
        .and_then(JsonValue::as_array)
        .is_some_and(|routes| routes.iter().any(targets_official));
    if !has_official_route {
        return false;
    }

    let mut changed = routing.remove("officialAuth").is_some();
    let Some(routes) = routing.get_mut("routes").and_then(JsonValue::as_array_mut) else {
        return changed;
    };
    for route in routes.iter_mut().filter(|route| targets_official(route)) {
        let Some(route) = route.as_object_mut() else {
            continue;
        };
        changed |= route.remove("authPolicy").is_some();
        changed |= route.remove("auth_policy").is_some();
        changed |= route.remove("auth").is_some();
        if let Some(upstream) = route.get_mut("upstream").and_then(JsonValue::as_object_mut) {
            changed |= upstream.remove("auth").is_some();
        }
    }
    changed
}

/// 从 route 中读取显式模型覆盖；没有覆盖时应交给目标 provider 自己的 model 配置。
fn explicit_codex_route_model_override<'a>(
    route: &'a JsonValue,
    request_model: &str,
) -> Option<&'a str> {
    let upstream = route.get("upstream").unwrap_or(route);
    upstream
        .get("modelMap")
        .or_else(|| upstream.get("model_map"))
        .and_then(|value| value.as_object())
        .and_then(|map| map.get(request_model))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .or_else(|| {
            upstream
                .get("upstreamModel")
                .or_else(|| upstream.get("upstream_model"))
                .or_else(|| upstream.get("model"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|model| !model.is_empty())
        })
        .or_else(|| {
            route
                .get("upstreamModel")
                .or_else(|| route.get("upstream_model"))
                .or_else(|| route.get("model"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|model| !model.is_empty())
        })
}

/// 读取 route 自己声明的第一个模型，用于跨模型 fallback 时的默认上游模型。
fn first_codex_route_model(route: &JsonValue) -> Option<&str> {
    let match_config = route.get("match").unwrap_or(route);
    match_config
        .get("models")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|model| model.as_str())
        .map(str::trim)
        .find(|model| !model.is_empty())
}

/// 解析 route 的上游 API 格式，并归一化到 provider meta 使用的枚举字符串。
fn codex_route_api_format<'a>(upstream: &'a JsonValue, route: &'a JsonValue) -> Option<&'a str> {
    upstream
        .get("wire_api")
        .or_else(|| upstream.get("wireApi"))
        .or_else(|| upstream.get("apiFormat"))
        .or_else(|| route.get("wire_api"))
        .or_else(|| route.get("wireApi"))
        .or_else(|| route.get("apiFormat"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|wire_api| !wire_api.is_empty())
        .map(|wire_api| match wire_api {
            "responses" => "openai_responses",
            "chat" => "openai_chat",
            "messages" => "openai_messages",
            other => other,
        })
}

/// 根据 route 的 auth source 写入 effective provider 认证信息。
///
/// `provider_config` 支持 route 自带 API key；`managed_account` / `managed_codex_oauth`
/// 只设置 meta，让现有 Codex OAuth adapter 继续负责 token 注入。
fn apply_codex_route_auth(
    upstream: &JsonValue,
    route: &JsonValue,
    settings: &mut Map<String, JsonValue>,
) {
    let auth_source = upstream
        .get("auth")
        .or_else(|| route.get("auth"))
        .and_then(|auth| auth.get("source"))
        .and_then(|value| value.as_str())
        .map(str::trim);

    if auth_source == Some("native_codex_auth") {
        settings.remove("auth");
        settings.remove("apiKey");
        settings.remove("api_key");
        settings.insert(
            CODEX_NATIVE_AUTH_PASSTHROUGH.to_string(),
            JsonValue::Bool(true),
        );
        return;
    }

    if auth_source == Some("account_pool") {
        settings.remove("auth");
        settings.remove("apiKey");
        settings.remove("api_key");
        settings.insert(
            CODEX_ACCOUNT_POOL_ENABLED.to_string(),
            JsonValue::Bool(true),
        );
        settings.insert(
            CODEX_NATIVE_AUTH_PASSTHROUGH.to_string(),
            JsonValue::Bool(false),
        );
        return;
    }

    if let Some(auth) = upstream.get("auth").or_else(|| route.get("auth")) {
        let mut should_insert_auth = true;
        if let Some(source) = auth_source {
            if matches!(source, "managed_account" | "managed_codex_oauth") {
                return;
            }
            if source == "provider_config" {
                let has_inline_key = auth
                    .get("OPENAI_API_KEY")
                    .or_else(|| auth.get("apiKey"))
                    .or_else(|| auth.get("api_key"))
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .is_some_and(|key| !key.is_empty());
                if !has_inline_key {
                    // provider_config 是 route 对现有 provider 鉴权的引用声明；没有内联 key 时不能覆盖原 auth。
                    should_insert_auth = false;
                }
            }
        }
        if should_insert_auth {
            settings.insert("auth".to_string(), auth.clone());
        }
    }
    if let Some(env) = upstream.get("env").or_else(|| route.get("env")).cloned() {
        settings.insert("env".to_string(), env);
    }
    if auth_source.is_some_and(|source| source != "provider_config") {
        // 托管账号 route 的鉴权必须由 meta/auth_binding 注入；忽略残留 apiKey，避免 UI 切换 auth source 后误走 Bearer。
        return;
    }
    if let Some(api_key) = upstream
        .get("apiKey")
        .or_else(|| upstream.get("api_key"))
        .or_else(|| route.get("apiKey"))
        .or_else(|| route.get("api_key"))
        .cloned()
    {
        if api_key
            .as_str()
            .map(str::trim)
            .is_some_and(|key| !key.is_empty())
        {
            let mut auth = Map::new();
            auth.insert(
                "OPENAI_API_KEY".to_string(),
                JsonValue::String(api_key.as_str().unwrap_or_default().to_string()),
            );
            settings.insert("auth".to_string(), JsonValue::Object(auth));
        }
        settings.insert("apiKey".to_string(), api_key);
    }
}

/// 判断 route 是否声明使用 CC Switch 托管的 Codex OAuth 账号。
fn codex_route_uses_managed_codex_oauth(upstream: &JsonValue, route: &JsonValue) -> bool {
    upstream
        .get("auth")
        .or_else(|| route.get("auth"))
        .and_then(|auth| auth.get("source"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .is_some_and(|source| matches!(source, "managed_account" | "managed_codex_oauth"))
}

fn codex_route_uses_account_pool(upstream: &JsonValue, route: &JsonValue) -> bool {
    upstream
        .get("auth")
        .or_else(|| route.get("auth"))
        .and_then(|auth| auth.get("source"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        == Some("account_pool")
}

/// 把 route 内联 auth 声明转换成 ProviderMeta 的托管账号绑定。
///
/// `managed_account` 使用标准 `AuthBinding` 字段；`managed_codex_oauth` 是 UI 友好的简写，
/// 自动归一化为 `authProvider = "codex_oauth"`。
fn codex_route_auth_binding(upstream: &JsonValue, route: &JsonValue) -> Option<AuthBinding> {
    let auth = upstream.get("auth").or_else(|| route.get("auth"))?;
    let source = auth
        .get("source")
        .and_then(|value| value.as_str())
        .map(str::trim)?;

    if source == "managed_account" {
        return serde_json::from_value(auth.clone()).ok();
    }

    if source == "managed_codex_oauth" {
        return Some(AuthBinding {
            source: AuthBindingSource::ManagedAccount,
            auth_provider: Some("codex_oauth".to_string()),
            account_id: auth
                .get("accountId")
                .or_else(|| auth.get("account_id"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|account_id| !account_id.is_empty())
                .map(ToString::to_string),
        });
    }

    None
}

/// 从单条 Codex route 中读取 Responses -> Chat reasoning 覆盖配置。
///
/// 用途：复合路由 provider 可能同时包含 OpenAI、DeepSeek、Qwen 等不同上游；
/// 每个上游的 thinking/effort 参数语义不同，必须允许 route 层覆盖全局推断结果。
fn codex_route_chat_reasoning_config(
    upstream: &JsonValue,
    route: &JsonValue,
) -> Option<CodexChatReasoningConfig> {
    upstream
        .get("codexChatReasoning")
        .or_else(|| upstream.get("codex_chat_reasoning"))
        .or_else(|| route.get("codexChatReasoning"))
        .or_else(|| route.get("codex_chat_reasoning"))
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .map(normalize_codex_chat_reasoning_config)
}

/// 从单条 Codex route 中读取缓存能力覆盖配置。
///
/// MultiRouter 里同一个外层 provider 可能同时路由到 OpenAI、DeepSeek、Qwen 等不同
/// 上游；缓存机制必须跟 route 走，不能只看外层 provider 名称。
fn codex_route_cache_config(upstream: &JsonValue, route: &JsonValue) -> Option<CodexCacheConfig> {
    upstream
        .get("codexCache")
        .or_else(|| upstream.get("codex_cache"))
        .or_else(|| route.get("codexCache"))
        .or_else(|| route.get("codex_cache"))
        .or_else(|| {
            route
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("codexCache"))
        })
        .or_else(|| {
            route
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("codex_cache"))
        })
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .map(normalize_codex_cache_config)
}

/// Whether a converted Codex Responses request may send `prompt_cache_key` to
/// its Chat Completions upstream. Unknown OpenAI-compatible gateways default to
/// false because many reject unsupported request fields with HTTP 400.
pub fn should_send_codex_chat_prompt_cache_key(provider: &Provider) -> bool {
    match provider
        .meta
        .as_ref()
        .and_then(|meta| meta.prompt_cache_routing.as_deref())
        .unwrap_or("auto")
    {
        "enabled" => return true,
        "disabled" => return false,
        _ => {}
    }

    let base_url = provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .and_then(|value| value.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|value| value.as_str())
                .and_then(extract_codex_base_url_from_toml)
        });

    let Some(base_url) = base_url else {
        return false;
    };
    let Ok(url) = url::Url::parse(&base_url) else {
        return false;
    };

    match url.host_str() {
        Some("api.openai.com") => true,
        Some("api.kimi.com") => {
            let path = url.path().trim_end_matches('/');
            path == "/coding" || path.starts_with("/coding/")
        }
        _ => false,
    }
}

/// Add a stable cache-routing key after Responses -> Chat conversion. An
/// explicit client key wins; otherwise only a real client-provided session ID
/// is eligible. Generated per-request UUIDs must never be used here.
pub fn inject_codex_chat_prompt_cache_key(
    provider: &Provider,
    chat_body: &mut JsonValue,
    explicit_key: Option<&str>,
    client_session_id: Option<&str>,
) -> bool {
    if !should_send_codex_chat_prompt_cache_key(provider) {
        return false;
    }

    let key = explicit_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .or_else(|| {
            client_session_id
                .map(str::trim)
                .filter(|session_id| !session_id.is_empty())
        });
    let Some(key) = key else {
        return false;
    };

    chat_body["prompt_cache_key"] = JsonValue::String(key.to_string());
    true
}

/// Whether this Codex provider's real upstream speaks the native Anthropic
/// Messages protocol (`/v1/messages`). The local Codex client always talks to CC
/// Switch through the Responses API, so CC Switch bridges Responses ⇄ Anthropic.
///
/// Determined solely from explicit config (apiFormat / wire_api); no base_url
/// guessing — Anthropic gateway addresses vary widely and guessing easily misfires.
pub fn codex_provider_uses_anthropic(provider: &Provider) -> bool {
    if let Some(api_format) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.api_format.as_deref())
        .or_else(|| {
            provider
                .settings_config
                .get("api_format")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            provider
                .settings_config
                .get("apiFormat")
                .and_then(|v| v.as_str())
        })
    {
        return is_anthropic_wire_api(api_format);
    }

    provider
        .settings_config
        .get("config")
        .and_then(|v| v.as_str())
        .and_then(extract_codex_wire_api_from_toml)
        .map(|wire_api| is_anthropic_wire_api(&wire_api))
        .unwrap_or(false)
}

pub fn should_convert_codex_responses_to_anthropic(provider: &Provider, endpoint: &str) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);

    matches!(
        path,
        "/responses" | "/v1/responses" | "/responses/compact" | "/v1/responses/compact"
    ) && codex_provider_uses_anthropic(provider)
}

/// Whether a native-Responses Codex upstream needs Codex `namespace`/plugin
/// tool declarations flattened before forwarding.
///
/// Codex 0.142+ emits ChatGPT-backend-private `{"type":"namespace",…}` tool
/// shapes that strict third-party Responses gateways reject with
/// `422 unknown variant "namespace"`. Only providers whose upstream is such a
/// strict native gateway need the flatten+restore pass; the Chat/Anthropic
/// transform paths already unwrap namespaces on their own. Currently that is the
/// managed xAI (Grok) OAuth provider — the first strict gateway cc-switch hit.
pub fn provider_needs_responses_namespace_flatten(provider: &Provider) -> bool {
    if provider.is_xai_oauth() {
        return true;
    }
    if codex_provider_uses_chat_completions(provider) || codex_provider_uses_anthropic(provider) {
        return false;
    }
    let base_url = provider
        .settings_config
        .get("base_url")
        .or_else(|| provider.settings_config.get("baseURL"))
        .and_then(JsonValue::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(JsonValue::as_str)
                .and_then(extract_codex_base_url_from_toml)
        });
    base_url
        .and_then(|base_url| url::Url::parse(base_url.trim()).ok())
        .and_then(|url| url.host_str().map(ToString::to_string))
        .is_some_and(|host| host.eq_ignore_ascii_case("api.x.ai"))
}

/// The single built-in official Codex provider.  Unlike managed Codex OAuth
/// providers used by Claude, this route receives authentication from the
/// calling Codex client (`requires_openai_auth = true`).
pub fn is_codex_official_provider(provider: &Provider) -> bool {
    provider
        .settings_config
        .get(CODEX_ACCOUNT_POOL_ENABLED)
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
        || (provider.category.as_deref() == Some("official")
            && (provider.id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
                || provider
                    .settings_config
                    .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false)))
}

/// Whether a Codex route is backed by OpenAI's official Responses service.
///
/// Managed Codex OAuth providers can have arbitrary user-facing IDs, and
/// schema-v2 routes retain their route ID after materialization. Consumers
/// that need to explain OpenAI status therefore use the effective provider
/// identity instead of matching the built-in `codex-official` ID.
pub fn is_openai_official_codex_provider(provider: &Provider) -> bool {
    provider.id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
        || provider_is_managed_codex_oauth(provider)
        || is_codex_official_provider(provider)
}

/// 判断 effective provider 是否明确由来向 Codex Desktop 登录态提供凭据。
///
/// `is_codex_official_provider` 还承担协议/目录识别，账号池 managed candidate 也会
/// 被它识别为 official Responses，因此不能用它单独决定 Authorization 透传。
pub(crate) fn provider_uses_native_codex_auth(provider: &Provider) -> bool {
    if let Some(native) = provider
        .settings_config
        .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
        .and_then(JsonValue::as_bool)
    {
        return native;
    }
    if provider
        .settings_config
        .get(CODEX_ACCOUNT_POOL_ENABLED)
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
    {
        return false;
    }

    if provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth")
    {
        return false;
    }

    if provider.category.as_deref() == Some("official")
        && provider.id == crate::database::CODEX_OFFICIAL_PROVIDER_ID
    {
        return true;
    }

    false
}

/// Resolve the model-catalog tool profile for a Codex provider using the SAME
/// Anthropic detection as the proxy router ([`codex_provider_uses_anthropic`]), so the
/// generated catalog never disagrees with the routed transform. A provider whose
/// Anthropic upstream is declared only via settings `apiFormat` or TOML `wire_api`
/// (not `meta.api_format`) would otherwise get a `ProxyChat` catalog and emit the
/// freeform `apply_patch` tool that the Anthropic transform then silently drops.
/// Non-Anthropic providers keep the existing `meta.api_format` classification.
pub fn resolve_codex_catalog_tool_profile(
    provider: &Provider,
) -> crate::codex_config::CodexCatalogToolProfile {
    use crate::codex_config::CodexCatalogToolProfile;
    if is_codex_official_provider(provider) {
        return CodexCatalogToolProfile::NativeResponses;
    }
    // xAI OAuth pins the native Responses profile regardless of editable
    // api_format, mirroring the Claude-side managed-provider invariant.
    if provider.is_xai_oauth() {
        return CodexCatalogToolProfile::NativeResponses;
    }
    if let Some(base_url) = provider_codex_base_url(provider) {
        match zhipu_codex_endpoint_protocol(&base_url) {
            Some(CodexResponsesUpstreamProtocol::Responses) => {
                return CodexCatalogToolProfile::NativeResponses;
            }
            Some(CodexResponsesUpstreamProtocol::Chat) => {
                return CodexCatalogToolProfile::ProxyChat;
            }
            _ => {}
        }
    }
    if codex_provider_uses_anthropic(provider) {
        return CodexCatalogToolProfile::Anthropic;
    }
    CodexCatalogToolProfile::from_api_format(
        provider.meta.as_ref().and_then(|m| m.api_format.as_deref()),
    )
}

/// Extract the real upstream model configured for a Codex provider.
pub fn codex_provider_upstream_model(provider: &Provider) -> Option<String> {
    provider
        .settings_config
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            provider
                .settings_config
                .get("config")
                .and_then(|v| v.as_str())
                .and_then(|config| {
                    crate::grok_config::extract_model_config(config)
                        .map(|model| model.model)
                        .or_else(|| extract_codex_model_from_toml(config))
                })
        })
}

/// Resolve catalog public IDs and aliases through the same row-selection
/// contract used by capability resolution. Excluded/ambiguous rows never map.
fn codex_provider_catalog_upstream_model_for_request(
    provider: &Provider,
    request_model: &str,
) -> Option<String> {
    match lookup_provider_catalog_model(provider, request_model) {
        CatalogModelLookup::Found(model)
            if model.get("enabled").and_then(JsonValue::as_bool) != Some(false) =>
        {
            ["upstreamModel", "upstream_model", "model", "id", "slug"]
                .iter()
                .filter_map(|field| model.get(*field).and_then(JsonValue::as_str))
                .map(str::trim)
                .find(|model| !model.is_empty())
                .map(ToString::to_string)
        }
        _ => None,
    }
}

/// Reject only explicit catalog exclusions or ambiguous identities. Missing
/// rows (including unloaded/absent catalogs) retain legacy passthrough semantics.
pub(crate) fn validate_codex_catalog_request_model(
    provider: &Provider,
    request_model: &str,
) -> Result<(), ProxyError> {
    let catalog_model =
        codex_route_canonical_model_for_request(provider, request_model).unwrap_or(request_model);
    match lookup_provider_catalog_model(provider, catalog_model) {
        CatalogModelLookup::Ambiguous => Err(ProxyError::ConfigError(format!(
            "Codex model `{}` has an ambiguous catalog identity; select a unique public model",
            request_model.trim()
        ))),
        CatalogModelLookup::Found(model)
            if model.get("enabled").and_then(JsonValue::as_bool) == Some(false) =>
        {
            Err(ProxyError::ConfigError(format!(
                "Codex model `{}` is excluded by the current provider catalog",
                request_model.trim()
            )))
        }
        _ => Ok(()),
    }
}

fn codex_catalog_request_model_is_blocked(provider: &Provider, model: &str) -> bool {
    validate_codex_catalog_request_model(provider, model).is_err()
}

/// Resolve route and catalog mappings shared by native and converted requests.
/// Provider-wide defaults belong only to the converted-request resolver.
fn codex_request_model_mapping(provider: &Provider, request_model: Option<&str>) -> Option<String> {
    provider
        .settings_config
        .get(CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE)
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            let request_model = request_model
                .map(str::trim)
                .filter(|model| !model.is_empty())?;
            codex_provider_catalog_upstream_model_for_request(provider, request_model)
        })
}

/// 将 Codex 请求体里的可见模型名改回真实上游模型名；route 显式覆盖优先于 catalog 默认映射。
pub fn apply_codex_request_upstream_model(
    provider: &Provider,
    body: &mut JsonValue,
) -> Option<String> {
    let request_model = body.get("model").and_then(JsonValue::as_str);
    if request_model.is_some_and(|model| codex_catalog_request_model_is_blocked(provider, model)) {
        return None;
    }
    let upstream_model = codex_request_model_mapping(provider, request_model)?;
    body["model"] = JsonValue::String(upstream_model.clone());
    Some(upstream_model)
}

/// For Codex Chat providers, ensure the request uses the configured upstream
/// model before converting the request to Chat Completions.
pub fn apply_codex_chat_upstream_model(
    provider: &Provider,
    body: &mut JsonValue,
) -> Option<String> {
    if !codex_provider_uses_chat_completions(provider) {
        return None;
    }
    apply_codex_upstream_model(provider, body)
}

#[cfg(test)]
thread_local! {
    pub(crate) static CODEX_MODEL_RESOLUTION_INPUT: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Resolve converted-request routing from its borrowed model identity alone.
/// History and tools are outside this API and cannot be copied by resolution.
pub fn resolve_codex_upstream_model(
    provider: &Provider,
    request_model: Option<&str>,
) -> Option<String> {
    #[cfg(test)]
    CODEX_MODEL_RESOLUTION_INPUT.with(|work| {
        let (calls, bytes) = work.get();
        work.set((calls + 1, bytes + request_model.map_or(0, str::len)));
    });
    // Excluded and ambiguous identities cannot revive an override or default.
    if request_model.is_some_and(|model| codex_catalog_request_model_is_blocked(provider, model)) {
        return None;
    }
    if provider
        .settings_config
        .get("codexResolvedRouteMatched")
        .and_then(JsonValue::as_bool)
        == Some(false)
    {
        return codex_provider_upstream_model(provider);
    }
    codex_request_model_mapping(provider, request_model)
        .or_else(|| codex_provider_upstream_model(provider))
}

/// Once a route matches a public model, only routing and protocol preparation
/// may set its wire model. Standalone and unmatched providers keep their
/// existing generic body override behavior.
pub(crate) fn codex_route_owns_request_model(provider: &Provider) -> bool {
    let settings = &provider.settings_config;
    settings
        .get("codexResolvedRouteMatched")
        .and_then(JsonValue::as_bool)
        == Some(true)
        && settings
            .get("codexResolvedRouteId")
            .and_then(JsonValue::as_str)
            .is_some_and(|id| !id.is_empty())
}

fn codex_route_canonical_model_for_request<'a>(
    provider: &'a Provider,
    model: &str,
) -> Option<&'a str> {
    let settings = &provider.settings_config;
    if !codex_route_owns_request_model(provider)
        || !settings["codexResolvedVisibleModel"]
            .as_str()
            .is_some_and(|visible| visible.trim().eq_ignore_ascii_case(model.trim()))
    {
        return None;
    }
    settings["codexResolvedCanonicalModel"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

/// Apply route or catalog model mapping for every converted Codex protocol.
pub fn apply_codex_upstream_model(provider: &Provider, body: &mut JsonValue) -> Option<String> {
    let upstream_model =
        resolve_codex_upstream_model(provider, body.get("model").and_then(JsonValue::as_str))?;
    body["model"] = JsonValue::String(upstream_model.clone());
    Some(upstream_model)
}

pub fn resolve_codex_chat_reasoning_config(
    provider: &Provider,
    body: &JsonValue,
) -> Option<CodexChatReasoningConfig> {
    resolve_codex_request_reasoning(provider, body).map(|(config, _)| config)
}

pub(crate) fn prepare_codex_request_reasoning_config(
    provider: &Provider,
    body: &mut JsonValue,
) -> Option<CodexChatReasoningConfig> {
    let (config, default_effort) = resolve_codex_request_reasoning(provider, body)?;
    if let Some(effort) = default_effort {
        body["reasoning"]["effort"] = JsonValue::String(effort.as_str().to_string());
    }
    Some(config)
}

fn resolve_codex_request_reasoning(
    provider: &Provider,
    body: &JsonValue,
) -> Option<(CodexChatReasoningConfig, Option<CodexReasoningEffort>)> {
    let requested_model = body
        .get("model")
        .and_then(JsonValue::as_str)
        .map(ToString::to_string)
        .or_else(|| codex_provider_upstream_model(provider))
        .unwrap_or_default();
    if codex_catalog_request_model_is_blocked(provider, &requested_model) {
        return None;
    }
    // Compiled route aliases belong to the router's public namespace, not the
    // target catalog. Resolve the canonical target row before mapping its native
    // controls, while retaining the admission guard for both identities.
    let capability_model = provider
        .settings_config
        .get("codexResolvedRouteId")
        .and_then(|_| provider.settings_config.get("codexResolvedCanonicalModel"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(&requested_model);
    if codex_catalog_request_model_is_blocked(provider, capability_model) {
        return None;
    }
    // The shared resolver owns capability precedence across configuration,
    // projections and requests. Legacy provider-wide transport metadata may
    // supply a fallback, but cannot replace a current resolved model contract.
    // Request-time detection remains a read-only TTL lookup; no network probe.
    let detection =
        crate::reasoning_capabilities::current_detection_for_provider(provider, capability_model);
    let resolved = crate::reasoning_capabilities::resolve_codex_model_capability(
        provider,
        capability_model,
        detection.as_ref(),
    );
    let inferred = infer_codex_chat_reasoning_config(provider, body);

    if let Some(capability) = resolved.capability {
        // The maintained Sublyx contract is also the default shown in the
        // picker for imports without model evidence. Use it when the client
        // leaves effort unset so the gateway cannot choose a different tier.
        let default_effort = if capability.source.as_deref() == Some("sublyx")
            && capability.confidence == Some(CapabilityConfidence::Maintained)
            && body.is_object()
            && body.get("reasoning").is_none_or(JsonValue::is_object)
            && !CodexReasoningProjection::has_explicit_controls(body)
            && crate::reasoning_capabilities::provider_metadata::detect_platform(provider)
                == Some("sublyx")
        {
            capability
                .default_effort
                .as_deref()
                .and_then(|effort| effort.parse().ok())
        } else {
            None
        };
        let config = codex_chat_reasoning_config_from_capability(capability);
        // Qwen/vLLM 输出预算安全下限与能力来源正交：能力派生配置同样需要。
        // 注意：这里只补预算下限，不纠正 thinking_param——能力声明是 thinking
        // 开关的权威来源，不得被推断覆盖（见 apply_qwen_vllm_safety_defaults）。
        let config = match inferred {
            Some(inferred) => apply_qwen_vllm_safety_defaults(config, &inferred),
            None => config,
        };
        return Some((config, default_effort));
    }

    // Compatibility only: old provider-wide transport settings remain usable
    // when the shared resolver has no current capability for this model.
    if let Some(config) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.codex_chat_reasoning.clone())
    {
        let mut config = normalize_codex_chat_reasoning_config(config);
        // 用户显式声明了厂商参数：声明本身即关闭契约，none 可翻译为上游关闭信号。
        config.disable_contract = true;
        let config = match inferred {
            Some(inferred) => merge_qwen_vllm_reasoning_defaults(config, inferred),
            None => config,
        };
        return Some((config, None));
    }

    // Finally, conservative platform/model transport inference.
    inferred.map(|config| (config, None))
}

/// Apply the canonical logical request once, keeping native Responses controls
/// nested even when the Provider's Chat capability uses a flat effort field.
pub fn apply_codex_native_responses_reasoning_effort(
    provider: &Provider,
    body: &mut JsonValue,
) -> Result<(), ProxyError> {
    apply_codex_native_reasoning_controls(provider, body, true)
}

/// Native Chat keeps its messages/tools intact but shares logical validation and
/// capability conversion with Responses-to-Chat, rather than bypassing it.
pub fn apply_codex_native_chat_reasoning(
    provider: &Provider,
    body: &mut JsonValue,
) -> Result<(), ProxyError> {
    apply_codex_native_reasoning_controls(provider, body, false)
}

fn apply_codex_native_reasoning_controls(
    provider: &Provider,
    body: &mut JsonValue,
    native_responses: bool,
) -> Result<(), ProxyError> {
    use super::transform_codex_chat::{
        apply_reasoning_options, normalized_codex_reasoning_request,
    };
    use serde_json::json;

    let mut logical = normalized_codex_reasoning_request(body)?;
    let resolved = resolve_codex_request_reasoning(provider, body);
    if let Some((_, Some(effort))) = &resolved {
        logical["reasoning"]["effort"] = json!(effort.as_str());
    }
    let effort = logical
        .pointer("/reasoning/effort")
        .and_then(JsonValue::as_str);
    let enabled = logical
        .pointer("/reasoning/enabled")
        .and_then(JsonValue::as_bool);
    let Some((mut config, _)) = resolved else {
        if effort == Some("ultra") {
            return Err(ProxyError::TransformError(
                "reasoning effort `ultra` cannot be mapped without a declared Provider contract"
                    .to_string(),
            ));
        }
        // Unknown contracts remain native. De-duplicate equivalent logical
        // aliases without guessing a capability or adding a vendor switch.
        if let Some(effort) = effort {
            let object = body.as_object_mut().ok_or_else(|| {
                ProxyError::TransformError(
                    "native Codex request body must be an object".to_string(),
                )
            })?;
            object.remove("reasoning_effort");
            if let Some(reasoning) = object
                .get_mut("reasoning")
                .and_then(JsonValue::as_object_mut)
            {
                reasoning.remove("effort");
            }
            if native_responses {
                body["reasoning"]["effort"] = json!(effort);
            } else {
                body["reasoning_effort"] = json!(effort);
            }
        }
        return Ok(());
    };
    let graded = config.supports_effort.unwrap_or(false);
    let forbidden = !graded && !config.supports_thinking.unwrap_or(false);
    if effort.is_none() && enabled.is_none() {
        // Ancillary summary/exclude alone does not enable reasoning. Existing
        // vendor-native switches are not logical effort and must not be remapped.
        if forbidden {
            CodexReasoningProjection::capture(&json!({})).apply(body);
        }
        return Ok(());
    }
    if graded {
        // Responses has one canonical nested reasoning wire shape, while native
        // Chat must honor the capability's declared parameter (for example the
        // flat `reasoning_effort` used by Sublyx/OpenAI-compatible gateways).
        // Rewriting the parameter unconditionally here makes a native Chat
        // request take the Responses path a second time and silently changes
        // the provider contract after the first mapping.
        if native_responses {
            config.effort_param = Some("reasoning.effort".to_string());
            config.thinking_param = Some("none".to_string());
        }
        if effort.is_none() {
            if enabled == Some(false) && config.disable_contract {
                logical["reasoning"]["effort"] = json!("none");
            } else {
                return Err(ProxyError::TransformError(
                    "graded native Codex reasoning requires an effort; Boolean intent cannot be represented by the declared Provider contract".to_string(),
                ));
            }
        }
    }
    let mut controls = json!({});
    apply_reasoning_options(&mut controls, &logical, Some(&config))?;
    // One shared projection replaces only known controls, retaining native
    // prompts, tools, summary/exclude, token budgets and unrelated template kwargs.
    CodexReasoningProjection::capture(&controls).apply(body);
    Ok(())
}

/// Prepare the model-dependent portion of every native third-party Responses
/// request through one boundary. Managed providers and compiled request-policy
/// providers must not diverge on reasoning effort or unknown-model fallback.
pub(crate) fn prepare_codex_native_responses_model(
    provider: &Provider,
    body: &mut JsonValue,
) -> Result<Option<String>, ProxyError> {
    if let Some(model) = body.get("model").and_then(JsonValue::as_str) {
        validate_codex_catalog_request_model(provider, model)?;
    }
    apply_codex_native_responses_reasoning_effort(provider, body)?;
    let preserve_future_grok = provider_needs_responses_namespace_flatten(provider)
        && body
            .get("model")
            .and_then(JsonValue::as_str)
            .is_some_and(super::transform_codex_responses_xai_sanitize::request_is_grok_model);
    if preserve_future_grok {
        if let Some(mapped) = apply_codex_request_upstream_model(provider, body) {
            return Ok(Some(mapped));
        }
        return Ok(body
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_string));
    }
    let upstream_model = apply_codex_upstream_model(provider, body);
    apply_sublyx_gemini_effort_to_wire_model(provider, body);
    Ok(upstream_model)
}

/// Sublyx publishes Gemini effort levels as model-ID variants
/// (`gemini-4-carbon-low`, `-medium`, `-high`, `-xhigh`) rather than through a
/// `reasoning.effort` wire control. This rewrite is scoped to that exact case:
/// the provider platform must be Sublyx, the final wire model must be a Gemini
/// family id, and the selected effort must be in the Gemini ladder. GPT rows on
/// the same provider and every OpenRouter row keep their existing wire body.
fn apply_sublyx_gemini_effort_to_wire_model(provider: &Provider, body: &mut JsonValue) {
    if crate::reasoning_capabilities::provider_metadata::detect_platform(provider) != Some("sublyx")
    {
        return;
    }
    let Some(effort) = body
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(JsonValue::as_str)
    else {
        return;
    };
    if !matches!(effort, "low" | "medium" | "high" | "xhigh") {
        return;
    }
    let Some(model) = body.get("model").and_then(JsonValue::as_str) else {
        return;
    };
    let normalized = model.trim().to_ascii_lowercase();
    let upstream = normalized.strip_suffix("-sublyx").unwrap_or(&normalized);
    if !upstream.starts_with("gemini-") {
        return;
    }
    let base = ["-low", "-medium", "-high", "-xhigh"]
        .iter()
        .find_map(|suffix| upstream.strip_suffix(suffix))
        .unwrap_or(upstream);
    let wire_model = format!("{base}-{effort}");
    if wire_model != normalized {
        body["model"] = JsonValue::String(wire_model);
    }
    // The variant is the control on this family; do not also send the Responses
    // effort parameter. Keep every other reasoning control (summary, tools).
    let reasoning_is_empty = body
        .get_mut("reasoning")
        .and_then(JsonValue::as_object_mut)
        .is_some_and(|reasoning| {
            reasoning.remove("effort");
            reasoning.is_empty()
        });
    if reasoning_is_empty {
        body.as_object_mut()
            .map(|object| object.remove("reasoning"));
    }
}

/// 把 Qwen/vLLM 运行时安全默认（输出预算下限）应用到能力派生配置。
///
/// 与 [`merge_qwen_vllm_reasoning_defaults`] 不同：不纠正 `thinking_param`——
/// 能力声明是 thinking 开关的权威来源，不得被推断覆盖。仅当推断结果明确识别
/// 为 Qwen/vLLM 时，才抬高缺失或过小的 `min_output_tokens`。
fn apply_qwen_vllm_safety_defaults(
    mut config: CodexChatReasoningConfig,
    inferred: &CodexChatReasoningConfig,
) -> CodexChatReasoningConfig {
    if !is_qwen_vllm_reasoning_defaults(inferred) {
        return config;
    }
    if let Some(min) = inferred.min_output_tokens {
        if config
            .min_output_tokens
            .map(|current| current < min)
            .unwrap_or(true)
        {
            config.min_output_tokens = Some(min);
        }
    }
    config
}

fn codex_chat_reasoning_config_from_capability(
    capability: super::codex_reasoning::CodexModelReasoningCapability,
) -> CodexChatReasoningConfig {
    let resolved = super::codex_reasoning::resolve_subagent_reasoning_capability(Some(&capability));
    let has_efforts =
        resolved.support_kind == super::codex_reasoning::ReasoningSupportKind::EffortLevels;
    let control_kind = capability.effective_control_kind();
    let boolean_thinking = capability.upstream.format == "boolean";
    let has_no_declared_control = matches!(
        control_kind,
        super::codex_reasoning::ReasoningControlKind::None
            | super::codex_reasoning::ReasoningControlKind::Unknown
    );
    let nested_reasoning_effort = matches!(
        capability.upstream.format.as_str(),
        "object" | "reasoning_object"
    ) && capability.upstream.parameter == "reasoning.effort";
    let openrouter_budget = control_kind == super::codex_reasoning::ReasoningControlKind::Budget
        && capability.upstream.format == "budget"
        && capability.upstream.parameter == "reasoning.max_tokens";
    let supported = capability.effective_support_status()
        == super::codex_reasoning::ReasoningSupportStatus::ConfirmedSupported;
    CodexChatReasoningConfig {
        supports_thinking: Some(supported),
        supports_effort: Some(has_efforts && !boolean_thinking),
        thinking_param: Some(if has_no_declared_control || nested_reasoning_effort {
            // No-control declarations cannot invent a vendor switch. For the
            // normalized reasoning object, effort (including declared `none`)
            // already owns the complete control; a parallel `thinking` object
            // belongs to a different upstream protocol.
            "none".to_string()
        } else if boolean_thinking {
            capability.upstream.parameter.clone()
        } else if openrouter_budget {
            // The documented reasoning object supports an independent boolean
            // switch. Codex effort labels do not specify a token budget: never
            // invent max_tokens values or emit a foreign `thinking` object.
            "reasoning.enabled".to_string()
        } else if capability.disable_allowed {
            "thinking".to_string()
        } else {
            "none".to_string()
        }),
        effort_param: Some(if has_efforts && !boolean_thinking {
            capability.upstream.parameter
        } else {
            "none".to_string()
        }),
        effort_value_mode: Some(encode_codex_capability_effort_mode(
            &resolved.codex_selectable_efforts,
            &resolved.effort_map,
        )),
        min_output_tokens: None,
        default_output_tokens: None,
        output_format: capability.output_format,
        // 能力声明显式携带关闭契约：disableAllowed=true 时 none 才翻译为关闭信号。
        disable_contract: capability.disable_allowed,
    }
}

fn encode_codex_capability_effort_mode(
    supported_efforts: &[super::codex_reasoning::CodexReasoningEffort],
    effort_map: &std::collections::BTreeMap<
        super::codex_reasoning::CodexReasoningEffort,
        super::codex_reasoning::CodexReasoningEffort,
    >,
) -> String {
    let allowed = supported_efforts
        .iter()
        .map(|effort| effort.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let mappings = effort_map
        .iter()
        .map(|(source, target)| format!("{}={}", source.as_str(), target.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    format!("capability|{allowed}|{mappings}")
}

/// 解析 Codex provider 当前请求应采用的缓存能力。
///
/// 读取顺序为显式 meta、route 物化后的 capabilities、最后按 provider/model 做保守推断；
/// 推断只用于解释和安全透传，绝不为未知第三方注入 OpenAI 私有缓存参数。
pub fn resolve_codex_cache_config(provider: &Provider, body: &JsonValue) -> CodexCacheConfig {
    if let Some(config) = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.codex_cache.clone())
    {
        return normalize_codex_cache_config(config);
    }

    if let Some(config) = provider
        .settings_config
        .get("codexResolvedCapabilities")
        .and_then(|capabilities| capabilities.get("codexCache"))
        .or_else(|| {
            provider
                .settings_config
                .get("codexResolvedCapabilities")
                .and_then(|capabilities| capabilities.get("codex_cache"))
        })
        .and_then(|value| serde_json::from_value(value.clone()).ok())
    {
        return normalize_codex_cache_config(config);
    }

    infer_codex_cache_config(provider, body)
}

/// 归一化缓存能力配置，兼容只写 cacheMode 的简化 route。
fn normalize_codex_cache_config(mut config: CodexCacheConfig) -> CodexCacheConfig {
    let mode = config
        .cache_mode
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mode == "openai_prompt_cache" {
        config.supports_prompt_cache_key = Some(config.supports_prompt_cache_key.unwrap_or(true));
        config.supports_prompt_cache_retention =
            Some(config.supports_prompt_cache_retention.unwrap_or(true));
        if config.usage_fields.is_empty() {
            config.usage_fields = vec![
                "usage.input_tokens_details.cached_tokens".to_string(),
                "usage.prompt_tokens_details.cached_tokens".to_string(),
            ];
        }
    }
    if mode == "deepseek_context_cache" && config.usage_fields.is_empty() {
        config.usage_fields = vec![
            "usage.prompt_cache_hit_tokens".to_string(),
            "usage.prompt_cache_miss_tokens".to_string(),
        ];
    }
    if matches!(
        mode.as_str(),
        "auto_prefix_cache" | "zai_context_cache" | "glm_context_cache"
    ) && config.usage_fields.is_empty()
    {
        config.usage_fields = vec!["usage.prompt_tokens_details.cached_tokens".to_string()];
    }
    config
}

/// 按 provider 家族做保守缓存能力推断。
///
/// 这里只有“不会破坏请求”的默认值：DeepSeek/GLM/Qwen 标成自动缓存但不启用
/// OpenAI cache 参数；只有官方 OpenAI/Codex OAuth 或明确 OpenAI provider 才启用
/// prompt_cache_key / prompt_cache_retention。
fn infer_codex_cache_config(provider: &Provider, body: &JsonValue) -> CodexCacheConfig {
    let model = body
        .get("model")
        .and_then(|value| value.as_str())
        .map(str::to_ascii_lowercase)
        .or_else(|| codex_provider_upstream_model(provider).map(|value| value.to_ascii_lowercase()))
        .unwrap_or_default();
    let provider_type = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        .unwrap_or("");
    let provider_text =
        format!("{} {} {}", provider.id, provider.name, provider_type).to_ascii_lowercase();

    let mut config = if provider_text.contains("deepseek") || model.contains("deepseek") {
        CodexCacheConfig {
            cache_mode: Some("deepseek_context_cache".to_string()),
            usage_fields: vec![
                "usage.prompt_cache_hit_tokens".to_string(),
                "usage.prompt_cache_miss_tokens".to_string(),
            ],
            ..CodexCacheConfig::default()
        }
    } else if provider_text.contains("z.ai")
        || provider_text.contains("zai")
        || provider_text.contains("glm")
        || model.contains("glm")
    {
        CodexCacheConfig {
            cache_mode: Some("glm_context_cache".to_string()),
            usage_fields: vec!["usage.prompt_tokens_details.cached_tokens".to_string()],
            ..CodexCacheConfig::default()
        }
    } else if provider_text.contains("dashscope")
        || provider_text.contains("qwen")
        || model.contains("qwen")
    {
        CodexCacheConfig {
            cache_mode: Some("qwen_context_cache".to_string()),
            usage_fields: vec![
                "usage.input_tokens_details.cached_tokens".to_string(),
                "usage.prompt_tokens_details.cached_tokens".to_string(),
                "usage.prompt_tokens_details.cache_creation_input_tokens".to_string(),
            ],
            ..CodexCacheConfig::default()
        }
    } else if provider_text.contains("codex_oauth")
        || provider_text.contains("openai official")
        || provider_text.trim() == "openai openai"
        || model.starts_with("gpt-")
        || model.starts_with('o')
    {
        CodexCacheConfig {
            cache_mode: Some("openai_prompt_cache".to_string()),
            supports_prompt_cache_key: Some(true),
            supports_prompt_cache_retention: Some(true),
            usage_fields: vec![
                "usage.input_tokens_details.cached_tokens".to_string(),
                "usage.prompt_tokens_details.cached_tokens".to_string(),
            ],
            ..CodexCacheConfig::default()
        }
    } else {
        CodexCacheConfig {
            cache_mode: Some("unknown".to_string()),
            ..CodexCacheConfig::default()
        }
    };

    if let Some(meta) = provider.meta.as_ref() {
        if config.prompt_cache_key.is_none() {
            config.prompt_cache_key = meta.prompt_cache_key.clone();
        }
        if config.prompt_cache_retention.is_none() {
            config.prompt_cache_retention = meta.prompt_cache_retention.clone();
        }
    }
    normalize_codex_cache_config(config)
}

fn normalize_codex_chat_reasoning_config(
    mut config: CodexChatReasoningConfig,
) -> CodexChatReasoningConfig {
    if config.supports_effort.unwrap_or(false) && config.supports_thinking.is_none() {
        config.supports_thinking = Some(true);
    }
    config
}

/// 合并 Qwen/vLLM 的运行时兼容默认值。
///
/// 历史 provider 可能已经持久化了 `thinkingParam=thinking` 且没有
/// `minOutputTokens` 的显式 meta；这会阻断 Qwen/vLLM 推断分支。只有当推断结果
/// 明确识别为 Qwen/vLLM 时，才纠正过时字段和过小显式预算，避免影响 DeepSeek、
/// OpenRouter 等需要完整显式覆盖的平台。
fn merge_qwen_vllm_reasoning_defaults(
    mut explicit: CodexChatReasoningConfig,
    inferred: CodexChatReasoningConfig,
) -> CodexChatReasoningConfig {
    if !is_qwen_vllm_reasoning_defaults(&inferred) {
        return explicit;
    }

    if explicit.supports_thinking.is_none() {
        explicit.supports_thinking = inferred.supports_thinking;
    }
    if explicit.supports_effort.is_none() {
        explicit.supports_effort = inferred.supports_effort;
    }

    let thinking_param = explicit
        .thinking_param
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let inferred_removes_implicit_qwen_toggle =
        inferred.thinking_param.as_deref() == Some("none") && thinking_param == "enable_thinking";
    if thinking_param.is_empty()
        || thinking_param == "thinking"
        || inferred_removes_implicit_qwen_toggle
    {
        explicit.thinking_param = inferred.thinking_param;
    }
    if explicit.effort_param.is_none() {
        explicit.effort_param = inferred.effort_param;
    }
    if explicit.effort_value_mode.is_none() {
        explicit.effort_value_mode = inferred.effort_value_mode;
    }
    if explicit.output_format.is_none() {
        explicit.output_format = inferred.output_format;
    }
    if let Some(inferred_min_output_tokens) = inferred.min_output_tokens {
        if explicit
            .min_output_tokens
            .map(|current| current < inferred_min_output_tokens)
            .unwrap_or(true)
        {
            explicit.min_output_tokens = Some(inferred_min_output_tokens);
        }
    }
    if let Some(inferred_default_output_tokens) = inferred.default_output_tokens {
        if explicit
            .default_output_tokens
            .map(|current| current < inferred_default_output_tokens)
            .unwrap_or(true)
        {
            explicit.default_output_tokens = Some(inferred_default_output_tokens);
        }
    }
    if explicit.default_output_tokens == Some(RETIRED_QWEN_VLLM_DEFAULT_OUTPUT_TOKENS)
        && inferred.default_output_tokens.is_none()
    {
        explicit.default_output_tokens = None;
    }

    normalize_codex_chat_reasoning_config(explicit)
}

/// 判断推断结果是否是 Qwen/vLLM 专用默认值。
fn is_qwen_vllm_reasoning_defaults(config: &CodexChatReasoningConfig) -> bool {
    matches!(
        config.thinking_param.as_deref(),
        Some("none" | "enable_thinking")
    ) && config.effort_param.as_deref() == Some("none")
        && config.min_output_tokens == Some(QWEN_VLLM_MIN_OUTPUT_TOKENS)
        && config.output_format.as_deref() == Some("reasoning_content")
}

fn infer_codex_chat_reasoning_config(
    provider: &Provider,
    body: &JsonValue,
) -> Option<CodexChatReasoningConfig> {
    let requested_model = body
        .get("model")
        .and_then(JsonValue::as_str)
        .map(ToString::to_string)
        .or_else(|| codex_provider_upstream_model(provider))
        .unwrap_or_default();
    if codex_catalog_request_model_is_blocked(provider, &requested_model) {
        return None;
    }
    // Reuse request mapping, including route overrides/defaults, rather than
    // inferring a vendor from a public alias unrelated to the upstream model.
    let mut model_body = serde_json::json!({"model": requested_model});
    let model = apply_codex_upstream_model(provider, &mut model_body)
        .unwrap_or(requested_model)
        .to_ascii_lowercase();
    let base_url = provider_codex_base_url(provider)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (name, _) =
        crate::reasoning_capabilities::provider_metadata::provider_platform_identity(provider);
    let name = name.to_ascii_lowercase();
    let platform = crate::reasoning_capabilities::provider_metadata::detect_platform(provider);

    if let Some(config) = infer_aggregator_platform_config(platform, &name, &base_url) {
        return Some(config);
    }

    // A known transport contract outranks foreign model/vendor text and route
    // labels. A capability miss is not permission to inherit another API's
    // wire fields. vLLM retains only the existing Qwen output-budget safety.
    let haystack = match platform {
        Some("sublyx") => return None,
        Some("vllm") if model.contains("qwen") => "qwen vllm".to_string(),
        Some("vllm") => return None,
        Some("deepseek") => "deepseek".to_string(),
        Some("zhipu") => "zhipu".to_string(),
        Some("dashscope") => "dashscope".to_string(),
        Some(_) => return None,
        None => format!("{name} {base_url} {model}"),
    };

    if haystack.contains("deepseek") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    // StepFun：step-3.5-flash-2603 支持 low/high 两档；step-3.7-flash
    // 支持 low/medium/high 三档，其余 step 模型不暴露 effort。2603 沿用
    // low_high 收敛映射；3.7 必须 passthrough，不能把 medium 塌成 high。
    // 第二个 OR 分支覆盖「经中转/聚合跑该模型、但平台 name/base_url 不含 stepfun」的情况。
    if haystack.contains("stepfun")
        || haystack.contains("step-3.5-flash-2603")
        || haystack.contains("step-3.7-flash")
    {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(model.contains("2603") || model.contains("step-3.7-flash")),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some(
                if model.contains("2603") {
                    "low_high"
                } else {
                    "passthrough"
                }
                .to_string(),
            ),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning".to_string()),
            disable_contract: false,
        });
    }

    if haystack.contains("kimi") || haystack.contains("moonshot") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    if haystack.contains("glm") || haystack.contains("zhipu") || haystack.contains("z.ai") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(true),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("reasoning_effort".to_string()),
            effort_value_mode: Some("deepseek".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    // 本地 / vLLM 托管的 Qwen 兼容端点会先输出 reasoning；Codex 小
    // `max_output_tokens` 请求容易被思考内容吃满，因此只声明显式预算的最小下限。
    // Codex 完全缺省时应继续交给 vLLM 自身默认策略，不能在路由层强行截断输出长度。
    if haystack.contains("qwen")
        && (haystack.contains("vllm") || haystack.contains("matrixminecraft"))
    {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            // Codex 的 `reasoning.effort=none` 是 OpenAI Responses 语义，不能在缺少
            // provider 明示关闭契约时擅自翻译成 Qwen chat-template 的 false。
            thinking_param: Some("none".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: Some(QWEN_VLLM_MIN_OUTPUT_TOKENS),
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    if haystack.contains("qwen") || haystack.contains("dashscope") || haystack.contains("bailian") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    if haystack.contains("minimax") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("reasoning_split".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_details".to_string()),
            disable_contract: false,
        });
    }

    if haystack.contains("mimo") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    None
}

/// 聚合 / 托管平台的 reasoning 接口由平台决定：同一个模型在不同平台参数可能完全不同
/// （DeepSeek 官方用 `thinking:{type}`、SiliconFlow 用 `enable_thinking`、
/// OpenRouter 用原生 `reasoning:{effort}` 对象）。仅以平台标识（name / base_url）判定，
/// 绝不掺入 model 名——model 名属于模型厂商，会把托管平台误判成模型官方接口。
fn infer_aggregator_platform_config(
    platform: Option<&str>,
    name: &str,
    base_url: &str,
) -> Option<CodexChatReasoningConfig> {
    // OpenRouter：用原生归一化对象 `reasoning: { effort }`（由 OpenRouter 翻译成各底层
    // 模型的正确推理参数，比顶层 OpenAI 别名 reasoning_effort 覆盖面更全）。effort 走
    // "openrouter" 值映射保留网关的 max 等原生值；逐模型能力声明在更早的
    // resolver 分支使用精确 effortMap，这里只处理缺少声明的通用兼容路径。
    // 安全降级：不发 `thinking:{type}`（OpenRouter 不认该字段），避免误配导致请求被拒。
    if platform == Some("openrouter") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(false),
            supports_effort: Some(true),
            thinking_param: Some("none".to_string()),
            effort_param: Some("reasoning.effort".to_string()),
            effort_value_mode: Some("openrouter".to_string()),
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("auto".to_string()),
            disable_contract: false,
        });
    }

    // SiliconFlow：平台级统一 `enable_thinking`，思维回传 reasoning_content。
    // 安全降级：不按 reasoning_effort 发 effort（平台用 thinking_budget 控制深度，
    // 发 reasoning_effort 反而可能不被接受）。
    if platform.is_none() && format!("{name} {base_url}").contains("siliconflow") {
        return Some(CodexChatReasoningConfig {
            supports_thinking: Some(true),
            supports_effort: Some(false),
            thinking_param: Some("enable_thinking".to_string()),
            effort_param: Some("none".to_string()),
            effort_value_mode: None,
            min_output_tokens: None,
            default_output_tokens: None,
            output_format: Some("reasoning_content".to_string()),
            disable_contract: false,
        });
    }

    None
}

fn is_chat_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "chat"
            | "chat_completions"
            | "chat-completions"
            | "openai_chat"
            | "openai-chat"
            | "openai_chat_completions"
    )
}

/// 把各种历史/兼容写法归一化成 Codex 上游协议枚举。
fn codex_upstream_protocol_from_api_format(value: &str) -> CodexResponsesUpstreamProtocol {
    if is_anthropic_wire_api(value) {
        return CodexResponsesUpstreamProtocol::Anthropic;
    }
    if is_openai_messages_wire_api(value) {
        return CodexResponsesUpstreamProtocol::Messages;
    }
    if is_chat_wire_api(value) {
        return CodexResponsesUpstreamProtocol::Chat;
    }
    CodexResponsesUpstreamProtocol::Responses
}

/// 判断是否为 OpenAI 的 Messages 风格 API：
/// `messages`/`openai_messages` 需要把 Responses 转换为 Chat 请求中的 `messages`。
fn is_openai_messages_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "openai_messages" | "openai-messages"
    )
}

fn is_anthropic_wire_api(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "anthropic" | "anthropic_messages" | "anthropic-messages" | "claude" | "messages"
    )
}

fn is_chat_completions_url(value: &str) -> bool {
    value
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/chat/completions")
}

/// Zhipu publishes protocol-specific Coding Plan endpoints. Their path is
/// authoritative when persisted metadata predates a preset update.
fn zhipu_codex_endpoint_protocol(value: &str) -> Option<CodexResponsesUpstreamProtocol> {
    if !crate::codex_config::codex_url_host_matches_any(value, &["bigmodel.cn", "z.ai"]) {
        return None;
    }
    let parsed = url::Url::parse(value.trim()).ok()?;
    let path = parsed.path().trim_end_matches('/').to_ascii_lowercase();
    if path == "/api/v1" {
        return Some(CodexResponsesUpstreamProtocol::Responses);
    }
    if path.contains("/paas/v4") || is_chat_completions_url(&path) {
        return Some(CodexResponsesUpstreamProtocol::Chat);
    }
    None
}

/// Zhipu's native Responses endpoint accepts `auto`, `low`, and `high` image
/// detail but rejects OpenAI's `original` value with `invalid_request`. Codex
/// marks `view_image` results with `original`, so one such item makes every
/// later turn in that thread fail. Mirror the Chat path's `original` -> `high`
/// mapping. Images sit either in message `content` or in tool `output` arrays.
pub(crate) fn apply_zhipu_native_responses_request_compat(
    provider: &Provider,
    body: &mut JsonValue,
) -> bool {
    let is_zhipu_responses = provider_codex_base_url(provider)
        .and_then(|base_url| zhipu_codex_endpoint_protocol(&base_url))
        .is_some_and(|protocol| protocol == CodexResponsesUpstreamProtocol::Responses);
    if !is_zhipu_responses {
        return false;
    }
    body.get_mut("input")
        .map(rewrite_original_image_detail)
        .unwrap_or(false)
}

fn rewrite_original_image_detail(value: &mut JsonValue) -> bool {
    let mut changed = false;
    match value {
        JsonValue::Object(map) => {
            let is_original_image = map.get("type").and_then(JsonValue::as_str)
                == Some("input_image")
                && map.get("detail").and_then(JsonValue::as_str) == Some("original");
            if is_original_image {
                map.insert("detail".to_string(), JsonValue::String("high".to_string()));
                changed = true;
            }
            for child in map.values_mut() {
                changed |= rewrite_original_image_detail(child);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                changed |= rewrite_original_image_detail(item);
            }
        }
        _ => {}
    }
    changed
}

/// 统一判断当前入口是否是 Codex Responses 路径。
///
/// 参数:
/// - `endpoint`: 本地代理收到或改写后的 endpoint，可带 query。
///   返回:
/// - `true` 表示该请求是 Codex `/responses` 或 `/responses/compact`。
///   副作用:
/// - 无。
pub(crate) fn is_codex_responses_endpoint(endpoint: &str) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);
    matches!(
        path,
        "/responses" | "/v1/responses" | "/responses/compact" | "/v1/responses/compact"
    )
}

pub(crate) fn is_codex_remote_compact_endpoint(endpoint: &str) -> bool {
    let path = endpoint
        .split_once('?')
        .map_or(endpoint, |(path, _query)| path);
    matches!(path, "/responses/compact" | "/v1/responses/compact")
}

/// 判断是否为已知的 OpenAI Chat Completions-only 兼容上游。
///
/// 用于兼容旧数据：一些 provider 曾经把 `wire_api` 误写成 `responses`，
/// 但真实服务端只提供 `/chat/completions`。
fn is_known_chat_completions_only_url(value: &str) -> bool {
    if let Some(protocol) = zhipu_codex_endpoint_protocol(value) {
        return protocol == CodexResponsesUpstreamProtocol::Chat;
    }
    let lower = value.trim().to_ascii_lowercase();
    is_chat_completions_url(&lower)
        || [
            "api.deepseek.com",
            "api.moonshot.cn",
            "dashscope.aliyuncs.com",
            "api.siliconflow.cn",
            "sensenova.cn",
            "openrouter.ai",
            "vllm",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// `scheme://host` 之后没有路径段的纯 origin 形式。`build_url` 在这种情况下
/// 会自动补 `/v1`；Stream Check 等同步生产路径的代码也需要同一判定。
pub fn is_origin_only_url(value: &str) -> bool {
    let trimmed = value.trim_end_matches('/');
    match trimmed.split_once("://") {
        Some((_scheme, rest)) => !rest.contains('/'),
        None => !trimmed.contains('/'),
    }
}

fn extract_codex_wire_api_from_toml(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<TomlValue>().ok()?;

    if let Some(active_provider) = doc.get("model_provider").and_then(|v| v.as_str()) {
        if let Some(wire_api) = doc
            .get("model_providers")
            .and_then(|providers| providers.get(active_provider))
            .and_then(|provider| provider.get("wire_api"))
            .and_then(|v| v.as_str())
        {
            return Some(wire_api.to_string());
        }
    }

    doc.get("wire_api")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn extract_codex_model_from_toml(config_text: &str) -> Option<String> {
    let doc = config_text.parse::<TomlValue>().ok()?;

    doc.get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToString::to_string)
}

fn extract_codex_base_url_from_toml(config_text: &str) -> Option<String> {
    // Canonical parser lives in codex_config; keep this thin alias so the
    // proxy hot path and the usage-credential resolver share one implementation.
    crate::codex_config::extract_codex_base_url(config_text)
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self
    }

    /// 检测是否为官方 Codex 客户端
    ///
    /// 匹配 User-Agent 模式: `^(codex_vscode|codex_cli_rs)/[\d.]+`
    #[allow(dead_code)]
    pub fn is_official_client(user_agent: &str) -> bool {
        CODEX_CLIENT_REGEX.is_match(user_agent)
    }

    /// 从 Provider 配置中提取 API Key
    fn extract_key(&self, provider: &Provider) -> Option<String> {
        // 1. 尝试从 env 中获取
        if let Some(env) = provider.settings_config.get("env") {
            if let Some(key) = env
                .get("OPENAI_API_KEY")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                return Some(key.to_string());
            }
        }

        // 2. 尝试从 auth 中获取 (Codex CLI 格式)
        if let Some(auth) = provider.settings_config.get("auth") {
            if let Some(key) = crate::codex_config::extract_codex_auth_api_key(auth) {
                return Some(key.to_string());
            }
        }

        // 3. 尝试直接获取
        if let Some(key) = provider
            .settings_config
            .get("apiKey")
            .or_else(|| provider.settings_config.get("api_key"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            return Some(key.to_string());
        }

        // 4. 尝试从 config 对象中获取
        if let Some(config) = provider.settings_config.get("config") {
            if let Some(key) = config
                .get("api_key")
                .or_else(|| config.get("apiKey"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|key| !key.is_empty())
            {
                return Some(key.to_string());
            }

            if let Some(config_str) = config.as_str() {
                if let Some((_, key)) = crate::grok_config::extract_credentials(config_str) {
                    return Some(key);
                }
                if let Some(key) =
                    crate::codex_config::extract_codex_experimental_bearer_token(config_str)
                {
                    return Some(key);
                }
            }
        }

        None
    }

    fn third_party_auth_strategy(provider: &Provider) -> AuthStrategy {
        if codex_provider_uses_anthropic(provider)
            && provider
                .meta
                .as_ref()
                .and_then(|meta| meta.api_key_field.as_deref())
                .is_some_and(|field| field.eq_ignore_ascii_case("ANTHROPIC_API_KEY"))
        {
            AuthStrategy::Anthropic
        } else {
            AuthStrategy::Bearer
        }
    }

    fn grouped_key_mode(provider: &Provider) -> &str {
        provider
            .settings_config
            .get("codexApiKeyGroupMode")
            .or_else(|| provider.settings_config.get("codex_api_key_group_mode"))
            .and_then(JsonValue::as_str)
            .filter(|mode| mode.eq_ignore_ascii_case("round_robin"))
            .unwrap_or("isolated")
    }

    fn catalog_api_key_group_id(model: &JsonValue) -> Option<&str> {
        model
            .get("apiKeyGroupId")
            .or_else(|| model.get("api_key_group_id"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|group_id| !group_id.is_empty())
    }

    fn group_keys(group: &JsonValue) -> Vec<&str> {
        let mut seen = HashSet::new();
        group
            .get("apiKeys")
            .or_else(|| group.get("api_keys"))
            .and_then(JsonValue::as_array)
            .map(|keys| {
                keys.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|key| !key.is_empty() && seen.insert(*key))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn order_isolated_group_keys(
        provider: &Provider,
        group: &JsonValue,
        mut keys: Vec<&str>,
        selection: CodexCredentialSelection,
    ) -> CodexGroupedKeys {
        let strategy = group
            .get("strategy")
            .and_then(JsonValue::as_str)
            .unwrap_or("round_robin");
        if keys.len() == 1
            || strategy.eq_ignore_ascii_case("fixed")
            || selection == CodexCredentialSelection::ProtocolProbe
        {
            return CodexGroupedKeys::Resolved(vec![keys[0].to_string()]);
        }
        if selection == CodexCredentialSelection::ProtocolLookup {
            return Self::rotating_key_requires_request();
        }

        let group_id = group
            .get("id")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("default");
        let index = if strategy.eq_ignore_ascii_case("random") {
            (Uuid::new_v4().as_u128() as usize) % keys.len()
        } else {
            let cursor_key = format!("{}:{group_id}", provider.id);
            let Some(index) = Self::advance_key_cursor(cursor_key, keys.len()) else {
                return CodexGroupedKeys::Unresolvable(format!(
                    "could not select an API key from group `{group_id}`"
                ));
            };
            index
        };
        if !selection.includes_alternates() {
            return CodexGroupedKeys::Resolved(vec![keys[index].to_string()]);
        }
        keys.rotate_left(index);
        CodexGroupedKeys::Resolved(keys.into_iter().map(str::to_string).collect())
    }

    fn advance_key_cursor(cursor_key: String, count: usize) -> Option<usize> {
        let mut cursors = CODEX_API_KEY_GROUP_CURSORS.lock().ok()?;
        let cursor = cursors.entry(cursor_key).or_insert(0);
        let index = *cursor % count;
        *cursor = cursor.wrapping_add(1);
        Some(index)
    }

    fn grouped_match_specificity(group: &JsonValue, model: &str) -> usize {
        if group
            .get("models")
            .and_then(JsonValue::as_array)
            .is_some_and(|models| {
                models.iter().any(|value| {
                    value
                        .as_str()
                        .is_some_and(|candidate| candidate.trim().eq_ignore_ascii_case(model))
                })
            })
        {
            return 1_000_000;
        }
        group
            .get("prefixes")
            .and_then(JsonValue::as_array)
            .map(|prefixes| {
                prefixes
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|prefix| {
                        !prefix.is_empty()
                            && model
                                .get(..prefix.len())
                                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                    })
                    .map(str::len)
                    .max()
                    .unwrap_or(0)
            })
            .filter(|length| *length > 0)
            .map(|length| 100_000 + length)
            .unwrap_or(0)
    }

    fn extract_grouped_keys(
        &self,
        provider: &Provider,
        request_model: &str,
        outbound_model: &str,
        selection: CodexCredentialSelection,
    ) -> CodexGroupedKeys {
        let groups = provider
            .settings_config
            .get("codexApiKeyGroups")
            .or_else(|| provider.settings_config.get("codex_api_key_groups"))
            .and_then(JsonValue::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let request_model = request_model.trim();
        let outbound_model = outbound_model.trim();
        if request_model.is_empty() || outbound_model.is_empty() {
            return CodexGroupedKeys::NotScoped;
        }

        if Self::grouped_key_mode(provider) == "isolated" {
            // The compiled route owns the binding for its visible alias. Several
            // isolated rows can have the same wire model and different keys.
            let canonical_model = codex_route_canonical_model_for_request(provider, request_model);
            let catalog_model = canonical_model.unwrap_or(request_model);
            let row = match lookup_provider_catalog_model(provider, catalog_model) {
                CatalogModelLookup::Found(row)
                    if row.get("enabled").and_then(JsonValue::as_bool) != Some(false) =>
                {
                    Some(row)
                }
                CatalogModelLookup::Missing
                    if canonical_model
                        .is_none_or(|canonical| canonical.eq_ignore_ascii_case(request_model)) =>
                {
                    None
                }
                _ => {
                    return CodexGroupedKeys::Unresolvable(format!(
                        "model `{request_model}` does not resolve to one enabled catalog row for credential selection"
                    ));
                }
            };
            let Some(group_id) = row.and_then(Self::catalog_api_key_group_id) else {
                if has_api_key_group_alias_marker(request_model)
                    || has_api_key_group_alias_marker(catalog_model)
                    || row.is_some_and(is_generated_api_key_group_model)
                {
                    return CodexGroupedKeys::Unresolvable(format!(
                        "model `{request_model}` is a key-group-scoped catalog alias but its catalog row has no `apiKeyGroupId`; refusing to fall back to the provider API key"
                    ));
                }
                return CodexGroupedKeys::NotScoped;
            };
            let mut matches = groups.iter().filter(|group| {
                group
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|candidate| candidate.trim() == group_id)
            });
            let Some(group) = matches.next() else {
                return CodexGroupedKeys::Unresolvable(format!(
                    "model `{request_model}` is bound to key group `{group_id}`, but that group no longer exists"
                ));
            };
            if matches.next().is_some() {
                return CodexGroupedKeys::Unresolvable(format!(
                    "model `{request_model}` is bound to key group `{group_id}`, but duplicate groups share that id"
                ));
            }
            if group.get("enabled").and_then(JsonValue::as_bool) == Some(false) {
                return CodexGroupedKeys::Unresolvable(format!(
                    "model `{request_model}` is bound to key group `{group_id}`, but that group is disabled"
                ));
            }
            let keys = Self::group_keys(group);
            if keys.is_empty() {
                return CodexGroupedKeys::Unresolvable(format!(
                    "model `{request_model}` is bound to key group `{group_id}`, but that group has no API keys"
                ));
            }
            return Self::order_isolated_group_keys(provider, group, keys, selection);
        }

        let mut selected_specificity = 0;
        let mut selected_keys = Vec::new();
        for group in groups {
            if group.get("enabled").and_then(JsonValue::as_bool) == Some(false) {
                continue;
            }
            let specificity = Self::grouped_match_specificity(group, outbound_model);
            if specificity == 0 || specificity < selected_specificity {
                continue;
            }
            let keys = Self::group_keys(group);
            if keys.is_empty() {
                continue;
            }
            if specificity > selected_specificity {
                selected_specificity = specificity;
                selected_keys.clear();
            }
            selected_keys.extend(keys);
        }
        if selected_keys.is_empty() {
            return CodexGroupedKeys::NotScoped;
        }
        let provider_key = self.extract_key(provider);
        let mut seen = HashSet::new();
        let mut keys = provider_key
            .as_deref()
            .into_iter()
            .chain(selected_keys)
            .filter(|key| seen.insert(*key))
            .collect::<Vec<_>>();
        if keys.len() == 1 || selection == CodexCredentialSelection::ProtocolProbe {
            return CodexGroupedKeys::Resolved(vec![keys[0].to_string()]);
        }
        if selection == CodexCredentialSelection::ProtocolLookup {
            return Self::rotating_key_requires_request();
        }
        let cursor_key = format!(
            "{}:pooled:{}:{}",
            provider.id,
            selected_specificity,
            outbound_model.to_ascii_lowercase()
        );
        let Some(index) = Self::advance_key_cursor(cursor_key, keys.len()) else {
            return CodexGroupedKeys::NotScoped;
        };
        if !selection.includes_alternates() {
            return CodexGroupedKeys::Resolved(vec![keys[index].to_string()]);
        }
        keys.rotate_left(index);
        CodexGroupedKeys::Resolved(keys.into_iter().map(str::to_string).collect())
    }

    pub(crate) fn resolve_auth_for_request_model(
        &self,
        provider: &Provider,
        request_model: Option<&str>,
        outbound_model: Option<&str>,
    ) -> Result<Option<AuthInfo>, ProxyError> {
        self.resolve_auth_candidates_for_model(
            provider,
            request_model,
            outbound_model,
            CodexCredentialSelection::Request {
                include_alternates: false,
            },
        )
        .map(|candidates| candidates.into_iter().next())
    }

    /// Select one starting credential per logical request, then list the
    /// remaining eligible keys in request-local order.
    pub(crate) fn resolve_auth_candidates_for_request_model(
        &self,
        provider: &Provider,
        request_model: Option<&str>,
        outbound_model: Option<&str>,
    ) -> Result<Vec<AuthInfo>, ProxyError> {
        self.resolve_auth_candidates_for_model(
            provider,
            request_model,
            outbound_model,
            CodexCredentialSelection::Request {
                include_alternates: true,
            },
        )
    }

    pub(super) fn resolve_auth_for_protocol_probe(
        &self,
        provider: &Provider,
        request_model: &str,
        outbound_model: &str,
    ) -> Result<Option<AuthInfo>, ProxyError> {
        self.resolve_auth_candidates_for_model(
            provider,
            Some(request_model),
            Some(outbound_model),
            CodexCredentialSelection::ProtocolProbe,
        )
        .map(|candidates| candidates.into_iter().next())
    }

    pub(super) fn resolve_auth_for_protocol_lookup(
        &self,
        provider: &Provider,
        request_model: &str,
        outbound_model: &str,
    ) -> Result<Option<AuthInfo>, ProxyError> {
        self.resolve_auth_candidates_for_model(
            provider,
            Some(request_model),
            Some(outbound_model),
            CodexCredentialSelection::ProtocolLookup,
        )
        .map(|candidates| candidates.into_iter().next())
    }

    fn rotating_key_requires_request() -> CodexGroupedKeys {
        CodexGroupedKeys::Unresolvable(
            "A rotating API-key group requires the selected request credential for protocol lookup"
                .to_string(),
        )
    }

    fn resolve_auth_candidates_for_model(
        &self,
        provider: &Provider,
        request_model: Option<&str>,
        outbound_model: Option<&str>,
        selection: CodexCredentialSelection,
    ) -> Result<Vec<AuthInfo>, ProxyError> {
        if !provider.uses_managed_account_auth() && !is_codex_official_provider(provider) {
            if let (Some(request_model), Some(outbound_model)) = (request_model, outbound_model) {
                match self.extract_grouped_keys(provider, request_model, outbound_model, selection)
                {
                    CodexGroupedKeys::Resolved(keys) => {
                        let strategy = Self::third_party_auth_strategy(provider);
                        return Ok(keys
                            .into_iter()
                            .map(|key| AuthInfo::new(key, strategy))
                            .collect());
                    }
                    CodexGroupedKeys::Unresolvable(message) => {
                        return Err(ProxyError::ConfigError(message));
                    }
                    CodexGroupedKeys::NotScoped => {}
                }
            }
        }
        Ok(self.extract_auth(provider).into_iter().collect())
    }
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderAdapter for CodexAdapter {
    fn name(&self) -> &'static str {
        "Codex"
    }

    fn extract_base_url(&self, provider: &Provider) -> Result<String, ProxyError> {
        #[cfg(test)]
        if let Some(url) = provider
            .settings_config
            .get("codexTestBaseUrl")
            .and_then(JsonValue::as_str)
        {
            return Ok(url.trim_end_matches('/').to_string());
        }

        // Codex v2 路由到 ChatGPT OAuth 时仍然固定使用 CodexAdapter；
        // 这里补齐托管账号 provider 的 base_url 语义，避免走普通 OpenAI 兼容配置解析。
        if provider_is_managed_codex_oauth(provider) || is_codex_official_provider(provider) {
            return Ok(super::CHATGPT_CODEX_BASE_URL.to_string());
        }

        // xAI OAuth: ignore editable provider base URLs and always use the xAI
        // API origin associated with the managed token.
        if provider.is_xai_oauth() {
            return Ok(super::XAI_API_BASE_URL.to_string());
        }

        for key in ["base_url", "baseURL", "baseUrl"] {
            if let Some(url) = provider
                .settings_config
                .get(key)
                .and_then(JsonValue::as_str)
                .filter(|url| !url.trim().is_empty())
            {
                return Ok(url.trim_end_matches('/').to_string());
            }
        }

        // Try the config object, then its selected TOML provider.
        if let Some(config) = provider.settings_config.get("config") {
            if let Some(url) = config.get("base_url").and_then(|v| v.as_str()) {
                return Ok(url.trim_end_matches('/').to_string());
            }

            // 尝试解析 TOML 字符串格式
            if let Some(config_str) = config.as_str() {
                if let Some(url) = extract_codex_base_url_from_toml(config_str) {
                    return Ok(url.trim_end_matches('/').to_string());
                }
                if let Some(url) = crate::grok_config::extract_base_url(config_str) {
                    return Ok(url.trim_end_matches('/').to_string());
                }
            }
        }

        Err(ProxyError::ConfigError(
            "Codex Provider 缺少 base_url 配置".to_string(),
        ))
    }

    fn extract_auth(&self, provider: &Provider) -> Option<AuthInfo> {
        // Native Desktop routes receive the caller's Authorization header.
        // Check this before legacy empty-official-seed inference, otherwise the
        // built-in codex-official row is mistaken for CCSM-managed OAuth.
        if provider_uses_native_codex_auth(provider) {
            return None;
        }

        // ChatGPT Codex OAuth 的真实 access_token 由 forwarder 动态换取；
        // adapter 这里只返回策略占位，保持和 ClaudeAdapter 的托管账号语义一致。
        if provider_is_managed_codex_oauth(provider) {
            return Some(AuthInfo::new(
                "codex_oauth_placeholder".to_string(),
                AuthStrategy::CodexOAuth,
            ));
        }

        // xAI OAuth (Grok subscription): placeholder credentials only; the real
        // access_token is resolved per-request by the forwarder via XaiOAuthManager.
        if provider.is_xai_oauth() {
            return Some(AuthInfo::new(
                "xai_oauth_placeholder".to_string(),
                AuthStrategy::XaiOAuth,
            ));
        }

        // Anthropic upstream: the auth field is chosen by the user in the UI (meta.apiKeyField).
        //   ANTHROPIC_API_KEY    → x-api-key (AuthStrategy::Anthropic)
        //   ANTHROPIC_AUTH_TOKEN → Authorization: Bearer (default, AuthStrategy::Bearer)
        // The two are mutually exclusive to avoid a 401 from the gateway receiving
        // both auth headers at once. All other Codex upstreams stay pure Bearer.
        let strategy = Self::third_party_auth_strategy(provider);
        self.extract_key(provider)
            .map(|key| AuthInfo::new(key, strategy))
    }

    fn build_url(&self, base_url: &str, endpoint: &str) -> String {
        let base_trimmed = base_url.trim_end_matches('/');
        let endpoint_trimmed = endpoint.trim_start_matches('/');

        // ChatGPT Codex 后端不是标准 OpenAI `/v1` 服务。Codex 客户端命中
        // 本地代理时会请求 `/v1/responses`，但上游真实路径必须是
        // `/backend-api/codex/responses`。这里在 CodexAdapter 层做归一化，
        // 避免多模型路由到托管 OAuth 时拼成不可用的
        // `/backend-api/codex/v1/responses`。
        if base_trimmed == "https://chatgpt.com/backend-api/codex" {
            let normalized_endpoint = endpoint_trimmed
                .strip_prefix("v1/")
                .unwrap_or(endpoint_trimmed);
            return format!("{base_trimmed}/{normalized_endpoint}");
        }

        // OpenAI/Codex 的 base_url 可能是：
        // - 纯 origin: https://api.openai.com  (需要自动补 /v1)
        // - 已含 /v1: https://api.openai.com/v1 (直接拼接)
        // - 自定义前缀: https://xxx/openai (不添加 /v1，直接拼接)

        let origin_only = is_origin_only_url(base_trimmed);
        let normalized_endpoint = if origin_only {
            if endpoint_trimmed.starts_with("v1/") {
                endpoint_trimmed.to_string()
            } else {
                format!("v1/{endpoint_trimmed}")
            }
        } else {
            endpoint_trimmed
                .strip_prefix("v1/")
                .unwrap_or(endpoint_trimmed)
                .to_string()
        };

        format!("{base_trimmed}/{normalized_endpoint}")
    }

    fn get_auth_headers(
        &self,
        auth: &AuthInfo,
    ) -> Result<Vec<(http::HeaderName, http::HeaderValue)>, ProxyError> {
        use super::adapter::auth_header_value;
        let bearer = format!("Bearer {}", auth.api_key);
        // OAuth 的 originator 必须在完整 header 合并后由 forwarder 统一覆盖，避免重复值。
        // Anthropic gateway: send only x-api-key (anthropic-version is filled in by
        // the forwarder). Mutually exclusive with Bearer to avoid a 401 from the
        // gateway receiving both auth headers at once.
        if auth.strategy == AuthStrategy::Anthropic {
            return Ok(vec![(
                http::HeaderName::from_static("x-api-key"),
                auth_header_value(&auth.api_key)?,
            )]);
        }
        Ok(vec![(
            http::HeaderName::from_static("authorization"),
            auth_header_value(&bearer)?,
        )])
    }
}

/// 判断任意 Codex provider 是否应使用托管 ChatGPT/Codex OAuth。
///
/// 新数据直接读取 `meta.providerType = "codex_oauth"`；旧版 official provider 可能只
/// 有 `auth.auth_mode = "chatgpt"` 和 OAuth tokens，且没有 base_url。第三方
/// OpenAI-compatible API profile 直接指向这类 provider 时不会经过 MultiRouter 物化，
/// 因此 adapter 本身也必须能识别它。
fn provider_is_managed_codex_oauth(provider: &Provider) -> bool {
    if provider
        .meta
        .as_ref()
        .and_then(|meta| meta.provider_type.as_deref())
        == Some("codex_oauth")
    {
        return true;
    }

    target_provider_looks_like_managed_codex_oauth(provider, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_compatibility::compile_provider_probe_candidate_for_model;
    use crate::proxy::providers::codex_oauth_auth::{
        CodexAccountPoolEntry, CodexAccountPoolPolicy, NATIVE_CODEX_ACCOUNT_ID,
    };
    use serde_json::json;
    use std::collections::HashMap;

    fn resolve_codex_request_compatibility(
        provider: &Provider,
        public_model: &str,
        upstream_model: &str,
        transport: TransportKind,
        db: &Database,
        now: i64,
    ) -> CodexRequestCompatibility {
        super::resolve_codex_request_compatibility(
            provider,
            public_model,
            upstream_model,
            transport,
            db,
            now,
            None,
        )
    }

    #[test]
    fn desktop_reasoning_classification_is_trusted_and_narrow() {
        let mut desktop = http::HeaderMap::new();
        desktop.insert(
            "originator",
            http::HeaderValue::from_static("Codex Desktop"),
        );
        let mut cli = http::HeaderMap::new();
        cli.insert("originator", http::HeaderValue::from_static("codex_cli_rs"));

        assert!(is_codex_desktop_reasoning_client(&desktop, true));
        assert!(!is_codex_desktop_reasoning_client(&desktop, false));
        assert!(!is_codex_desktop_reasoning_client(&cli, true));
        assert_eq!(
            adapt_codex_reasoning_projection_for_desktop(
                ReasoningProjection::RawReasoningText,
                true,
            ),
            ReasoningProjection::ReasoningSummary
        );
        assert_eq!(
            adapt_codex_reasoning_projection_for_desktop(
                ReasoningProjection::RawReasoningText,
                false,
            ),
            ReasoningProjection::RawReasoningText
        );
    }

    #[test]
    fn capability_effort_mode_keeps_wide_mappings_for_narrow_selectable() {
        let capability =
            crate::proxy::providers::codex_reasoning::builtin_reasoning_capability_for_model(
                "deepseek-v4-flash",
            )
            .expect("deepseek builtin");
        let resolved =
            crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(Some(
                &capability,
            ));
        let mode = encode_codex_capability_effort_mode(
            &resolved.codex_selectable_efforts,
            &resolved.effort_map,
        );
        // allowed 收窄为真实档位；mappings 保留 medium/xhigh 上游映射（宽映射兜底），
        // 并由 resolver 补全 Codex 阶梯上未声明档位的最近档钳制（minimal→low、ultra→max）
        assert_eq!(
            mode,
            "capability|low,high,max|minimal=low,low=low,medium=high,high=high,xhigh=high,max=max,ultra=max"
        );
    }

    fn create_provider(config: serde_json::Value) -> Provider {
        Provider {
            id: "test".to_string(),
            name: "Test Codex".to_string(),
            settings_config: config,
            website_url: None,
            category: Some("codex".to_string()),
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    #[test]
    fn reasoning_content_mode_explicit_inject_overrides_default() {
        let provider = create_provider(json!({
            "base_url": "https://gateway.example/v1",
            "reasoningContentMode": "inject_content"
        }));
        assert_eq!(
            resolve_reasoning_content_mode(&provider),
            ReasoningContentMode::InjectContent
        );
    }

    #[test]
    fn reasoning_content_mode_explicit_passthrough_is_preserved() {
        let provider = create_provider(json!({
            "base_url": "https://api.deepseek.com/v1",
            "reasoning_content_mode": "passthrough"
        }));
        assert_eq!(
            resolve_reasoning_content_mode(&provider),
            ReasoningContentMode::Passthrough
        );
    }

    #[test]
    fn reasoning_content_mode_auto_injects_deepseek_only() {
        let deepseek = create_provider(json!({
            "base_url": "https://api.deepseek.com/v1"
        }));
        let unknown = create_provider(json!({
            "base_url": "https://gateway.example/v1"
        }));
        assert_eq!(
            resolve_reasoning_content_mode(&deepseek),
            ReasoningContentMode::InjectContent
        );
        assert_eq!(
            resolve_reasoning_content_mode(&unknown),
            ReasoningContentMode::Passthrough
        );
    }

    fn multirouter_with_routes(
        routes: serde_json::Value,
        official_auth: Option<serde_json::Value>,
    ) -> Provider {
        let mut routing = json!({
            "enabled": true,
            "routes": routes,
        });
        if let Some(official_auth) = official_auth {
            routing["officialAuth"] = official_auth;
        }
        create_provider(json!({ "codexRouting": routing }))
    }

    #[test]
    fn codex_route_auth_source_supports_v1_and_v2_shapes() {
        assert_eq!(
            codex_route_auth_source(&json!({
                "upstream": { "auth": { "source": "native_codex_auth" } }
            })),
            Some("native_codex_auth")
        );
        assert_eq!(
            codex_route_auth_source(&json!({
                "authPolicy": { "source": "provider_config" }
            })),
            Some("provider_config")
        );
        assert_eq!(
            codex_route_auth_source(&json!({
                "auth": { "source": "managed_codex_oauth" }
            })),
            Some("managed_codex_oauth")
        );
        assert_eq!(
            codex_route_auth_source(&json!({
                "auth_policy": { "source": "account_pool" }
            })),
            Some("account_pool")
        );
        assert_eq!(codex_route_auth_source(&json!({})), None);
        assert_eq!(
            codex_route_auth_source(&json!({
                "upstream": {"auth": {}},
                "authPolicy": {"source": "native_codex_auth"}
            })),
            Some("native_codex_auth"),
            "an empty legacy container must not shadow the v2 declaration"
        );
        assert_eq!(
            codex_route_auth_source(&json!({
                "upstream": {"auth": {"source": "provider_config"}},
                "authPolicy": {"source": "native_codex_auth"}
            })),
            Some("native_codex_auth"),
            "the canonical v2 declaration owns auth when stale legacy data coexists"
        );
    }

    #[test]
    fn codex_multirouter_auth_facade_reads_v2_auth_policy() {
        let provider = multirouter_with_routes(
            json!([{
                "id": "official-route",
                "enabled": true,
                "targetProviderId": "codex-official",
                "authPolicy": { "source": "native_codex_auth" }
            }]),
            None,
        );

        assert_eq!(
            classify_codex_multirouter_auth_facade(&provider, None),
            CodexMultiRouterAuthFacade::NativeMixed
        );
    }

    #[test]
    fn grok_build_toml_exposes_upstream_credentials_and_model() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "config": r#"
[models]
default = "grok-4.5"

[model."grok-4.5"]
model = "upstream-grok-model"
base_url = "https://relay.example.com/v1/"
name = "Example Relay"
api_key = "grok-secret"
api_backend = "responses"
context_window = 500000
"#
        }));

        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            "https://relay.example.com/v1"
        );
        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "grok-secret");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
        assert_eq!(
            codex_provider_upstream_model(&provider).as_deref(),
            Some("upstream-grok-model")
        );
    }

    #[test]
    fn official_provider_uses_fixed_chatgpt_backend_without_stored_key() {
        let mut provider = create_provider(json!({ "auth": {}, "config": "" }));
        provider.id = "codex-official".to_string();
        provider.category = Some("official".to_string());
        let adapter = CodexAdapter::new();

        assert!(is_codex_official_provider(&provider));
        assert_eq!(
            adapter
                .extract_base_url(&provider)
                .expect("official base url"),
            "https://chatgpt.com/backend-api/codex"
        );
        assert!(adapter.extract_auth(&provider).is_none());
        assert_eq!(
            adapter.build_url(
                "https://chatgpt.com/backend-api/codex",
                "/responses/compact"
            ),
            "https://chatgpt.com/backend-api/codex/responses/compact"
        );
    }

    fn pool_policy(enabled: bool, native_enabled: bool) -> CodexAccountPoolPolicy {
        CodexAccountPoolPolicy {
            enabled,
            entries: vec![
                CodexAccountPoolEntry {
                    account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                    enabled: native_enabled,
                    reserve_percent: 5.0,
                },
                CodexAccountPoolEntry {
                    account_id: "managed-account".to_string(),
                    enabled: true,
                    reserve_percent: 5.0,
                },
            ],
            desktop_account_id: None,
        }
    }

    #[test]
    fn codex_multirouter_auth_facade_classifies_explicit_route_sources() {
        let native = multirouter_with_routes(
            json!([{
                "id": "official",
                "enabled": true,
                "upstream": { "auth": { "source": "native_codex_auth" } }
            }]),
            Some(json!({ "mode": "desktop_current_login" })),
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&native, None),
            CodexMultiRouterAuthFacade::NativeMixed
        );

        let managed = multirouter_with_routes(
            json!([{
                "id": "official",
                "enabled": true,
                "upstream": { "auth": { "source": "managed_codex_oauth", "accountId": "managed-account" } }
            }]),
            Some(json!({ "mode": "managed_oauth", "accountId": "managed-account" })),
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&managed, None),
            CodexMultiRouterAuthFacade::FullyManaged
        );

        let provider_config = multirouter_with_routes(
            json!([{
                "id": "third-party",
                "enabled": true,
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
            None,
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&provider_config, None),
            CodexMultiRouterAuthFacade::FullyManaged
        );
    }

    #[test]
    fn codex_multirouter_auth_facade_uses_enabled_account_pool_entries() {
        let router = multirouter_with_routes(
            json!([{
                "id": "official-pool",
                "enabled": true,
                "upstream": { "auth": { "source": "account_pool" } }
            }]),
            Some(json!({ "mode": "account_pool" })),
        );

        assert_eq!(
            classify_codex_multirouter_auth_facade(&router, Some(&pool_policy(true, true))),
            CodexMultiRouterAuthFacade::NativeMixed
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&router, Some(&pool_policy(true, false))),
            CodexMultiRouterAuthFacade::FullyManaged
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&router, Some(&pool_policy(false, true))),
            CodexMultiRouterAuthFacade::FullyManaged,
            "a globally disabled pool cannot currently select Desktop auth"
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&router, None),
            CodexMultiRouterAuthFacade::LegacyPreserved,
            "without a pool snapshot the backend must not guess credential ownership"
        );
    }

    #[test]
    fn standalone_official_pool_facade_tracks_desktop_membership() {
        let mut provider = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::AccountPool,
                account_id: None,
            }),
            ..Default::default()
        });

        assert_eq!(
            classify_codex_provider_auth_facade(&provider, None, Some(&pool_policy(true, true))),
            CodexMultiRouterAuthFacade::NativeMixed
        );
        assert_eq!(
            classify_codex_provider_auth_facade(&provider, None, Some(&pool_policy(true, false))),
            CodexMultiRouterAuthFacade::FullyManaged
        );
    }

    #[test]
    fn multirouter_facade_reads_latest_official_provider_auth() {
        let router = multirouter_with_routes(
            json!([{
                "id": "official",
                "enabled": true,
                "targetProviderId": "codex-official",
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
            None,
        );
        let mut official = Provider::with_id(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        official.meta = Some(ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::AccountPool,
                account_id: None,
            }),
            ..Default::default()
        });
        let providers = HashMap::from([(official.id.clone(), official)]);

        assert_eq!(
            classify_codex_provider_auth_facade(
                &router,
                Some(&providers),
                Some(&pool_policy(true, true))
            ),
            CodexMultiRouterAuthFacade::NativeMixed
        );
        assert_eq!(
            classify_codex_provider_auth_facade(
                &router,
                Some(&providers),
                Some(&pool_policy(true, false))
            ),
            CodexMultiRouterAuthFacade::FullyManaged
        );
    }

    #[test]
    fn codex_multirouter_auth_facade_ignores_disabled_routes_and_preserves_ambiguity() {
        let router = multirouter_with_routes(
            json!([
                {
                    "id": "disabled-native",
                    "enabled": false,
                    "upstream": { "auth": { "source": "native_codex_auth" } }
                },
                {
                    "id": "managed",
                    "enabled": true,
                    "upstream": { "auth": { "source": "managed_account" } }
                }
            ]),
            None,
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&router, None),
            CodexMultiRouterAuthFacade::FullyManaged
        );

        let ambiguous = multirouter_with_routes(
            json!([{
                "id": "legacy",
                "enabled": true,
                "upstream": { "apiFormat": "openai_responses" }
            }]),
            None,
        );
        assert_eq!(
            classify_codex_multirouter_auth_facade(&ambiguous, None),
            CodexMultiRouterAuthFacade::LegacyPreserved
        );
    }

    #[test]
    /// Codex OAuth adapter 只提供认证头，来源身份由 forwarder 在最终出站阶段统一写入。
    fn test_codex_oauth_auth_headers_defer_originator_to_forwarder() {
        let adapter = CodexAdapter::new();
        let auth = AuthInfo::new("oauth-token".to_string(), AuthStrategy::CodexOAuth);

        let headers = adapter.get_auth_headers(&auth).expect("OAuth headers");

        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0.as_str(), "authorization");
        assert_eq!(headers[0].1.to_str().unwrap(), "Bearer oauth-token");
    }

    #[test]
    fn test_codex_responses_provider_does_not_convert_to_chat() {
        let mut provider = create_provider(json!({
            "config": r#"model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
base_url = "https://www.matrixminecraft.cn:24443/ccswitch/v1"
wire_api = "responses"
experimental_bearer_token = "ccsw-test"
"#,
        }));
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        assert!(!codex_provider_uses_chat_completions(&provider));
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_responses_provider_ignores_stale_top_level_proxy_url() {
        let mut provider = create_provider(json!({
            "config": r#"base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
model = "gpt-5.5"
model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
base_url = "https://www.matrixminecraft.cn:24443/ccswitch/v1"
wire_api = "responses"
experimental_bearer_token = "ccsw-test"

[model_providers.codex_model_router_v2]
name = "OpenAI Multi-Model Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "PROXY_MANAGED"
"#,
        }));
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        assert_eq!(
            extract_codex_base_url_from_toml(
                provider
                    .settings_config
                    .get("config")
                    .and_then(|value| value.as_str())
                    .expect("config toml")
            )
            .as_deref(),
            Some("https://www.matrixminecraft.cn:24443/ccswitch/v1")
        );
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/responses"
        ));
    }

    #[test]
    fn test_codex_model_route_resolves_deepseek_chat_provider() {
        let provider = create_provider(json!({
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash" },
                    { "model": "gpt-5.5" }
                ]
            },
            "codexModelRoutes": [
                {
                    "id": "deepseek",
                    "name": "DeepSeek",
                    "models": ["deepseek-v4-flash", "deepseek-v4-pro"],
                    "base_url": "https://api.deepseek.com",
                    "wire_api": "chat",
                    "auth": { "OPENAI_API_KEY": "sk-deepseek" }
                }
            ]
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("deepseek route");

        assert_eq!(routed.name, "DeepSeek");
        assert_eq!(
            routed.settings_config["base_url"],
            "https://api.deepseek.com"
        );
        assert_eq!(
            codex_route_persistent_provider(&routed),
            ("test", "Test Codex")
        );
        assert_eq!(
            routed
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_chat")
        );
        assert!(should_convert_codex_responses_to_chat(
            &routed,
            "/responses"
        ));
    }

    #[test]
    fn test_codex_route_target_provider_reuses_provider_conversion_config() {
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "deepseek",
                    "label": "DeepSeek Route",
                    "targetProviderId": "codex-deepseek",
                    "match": { "models": ["deepseek-v4-flash"] }
                }]
            }
        }));
        let mut target = Provider::with_id(
            "codex-deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "base_url": "https://api.deepseek.com",
                "auth": { "OPENAI_API_KEY": "sk-target" },
                "model": "deepseek-chat"
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        let routed =
            resolve_codex_model_routed_provider(&router, &json!({ "model": "deepseek-v4-flash" }))
                .expect("deepseek route");
        assert_eq!(
            codex_route_target_provider_id(&routed),
            Some("codex-deepseek")
        );

        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(materialized.id, "test::route::deepseek");
        assert_eq!(
            materialized.settings_config["base_url"],
            "https://api.deepseek.com"
        );
        assert_eq!(materialized.settings_config["model"], "deepseek-chat");
        assert_eq!(
            codex_route_persistent_provider(&materialized),
            ("test", "Test Codex")
        );
        assert!(should_convert_codex_responses_to_chat(
            &materialized,
            "/v1/responses"
        ));
    }

    #[test]
    fn routed_reasoning_detection_uses_target_cache_without_same_model_provider_bleed() {
        use crate::reasoning_capabilities::{
            detection_cache, ProviderCapabilitySnapshot, ReasoningCapabilitySnapshot,
        };

        // New evidence is stored under canonical wire identity. Both public
        // and wire request identities must resolve the same target-scoped cache.
        // UUIDs isolate global TTL state without clearing other tests' snapshots.
        for request_uses_wire_identity in [false, true] {
            let suffix = uuid::Uuid::new_v4();
            let public_model = format!("custom-public-{suffix}");
            let wire_model = format!("custom-wire-{suffix}");
            for (index, accepted_effort) in ["low", "high"].into_iter().enumerate() {
                let target_id = format!("custom-target-{index}-{suffix}");
                let target = Provider::with_id(
                    target_id.clone(),
                    format!("Custom target {index}"),
                    json!({
                        "baseUrl": "https://gateway.example/v1",
                        "apiFormat": "openai_responses",
                        "modelCatalog": {"models": [{
                            "model": public_model,
                            "upstreamModel": wire_model
                        }]}
                    }),
                    None,
                );
                detection_cache()
                    .lock()
                    .unwrap()
                    .insert(ProviderCapabilitySnapshot {
                        provider_key: target_id.clone(),
                        model: wire_model.clone(),
                        fetched_at: 1,
                        source: "provider_metadata".into(),
                        evidence_scope:
                            crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
                                &target.settings_config,
                                &public_model,
                            ),
                        reasoning: Some(ReasoningCapabilitySnapshot {
                            supported_efforts: vec![accepted_effort.into()],
                            default_effort: Some(accepted_effort.into()),
                            mandatory: true,
                            upstream_format: Some("reasoning_object".into()),
                            upstream_parameter: Some("reasoning.effort".into()),
                            ..Default::default()
                        }),
                    });
                let mut wrapper = create_provider(json!({
                    "codexResolvedTargetProviderId": "stale-target",
                    "codexResolvedTargetProviderName": "stale-name"
                }));
                wrapper.id = format!("router::route::route-{index}-{suffix}");
                wrapper.name = "Display-only route label".into();
                let routed = materialize_codex_routed_provider_from_target(&wrapper, &target);
                assert_eq!(
                    routed.settings_config[CODEX_RESOLVED_TARGET_PROVIDER_ID],
                    target_id
                );
                assert_eq!(
                    routed.settings_config[CODEX_RESOLVED_TARGET_PROVIDER_NAME],
                    target.name
                );
                let mut request = json!({
                    "model": if request_uses_wire_identity { &wire_model } else { &public_model },
                    "input": "test",
                    "reasoning": {"effort": "medium"}
                });
                prepare_codex_native_responses_model(&routed, &mut request)
                    .expect("target-scoped detected contract maps the request");
                assert_eq!(
                    request["reasoning"]["effort"], accepted_effort,
                    "each routed target must use only its own metadata cache"
                );
                assert_eq!(request["model"], wire_model);
            }
        }
    }

    #[test]
    fn test_codex_route_target_provider_infers_legacy_official_oauth_base_url() {
        let adapter = CodexAdapter::new();
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "provider_config" }
                    }
                }]
            }
        }));
        let target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "auth": {
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "managed-access-token"
                    }
                },
                "config": "model_reasoning_effort = \"medium\"\n"
            }),
            None,
        );

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.5" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(
            materialized
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            adapter.extract_base_url(&materialized).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.extract_auth(&materialized).unwrap().strategy,
            AuthStrategy::CodexOAuth
        );
        assert_eq!(
            adapter.build_url(
                &adapter.extract_base_url(&materialized).unwrap(),
                "/v1/responses"
            ),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn test_codex_route_target_provider_infers_official_oauth_from_router_auth() {
        let adapter = CodexAdapter::new();
        let router = create_provider(json!({
            "auth": {
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "router-managed-access-token"
                }
            },
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    }
                }],
                "defaultRouteId": "router-codex-official"
            }
        }));
        let target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "auth": {},
                "config": ""
            }),
            None,
        );

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.5" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(
            materialized
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            adapter.extract_base_url(&materialized).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.extract_auth(&materialized).unwrap().strategy,
            AuthStrategy::CodexOAuth
        );
    }

    #[test]
    fn test_codex_route_target_provider_uses_desktop_oauth_for_empty_official_seed() {
        let adapter = CodexAdapter::new();
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "provider_config" }
                    }
                }],
                "defaultRouteId": "router-codex-official"
            }
        }));
        let mut target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "auth": {},
                "config": ""
            }),
            None,
        );
        target.category = Some("official".to_string());

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.5" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert!(materialized
            .meta
            .as_ref()
            .and_then(|meta| meta.provider_type.as_deref())
            .is_none());
        assert_eq!(
            adapter.extract_base_url(&materialized).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert!(adapter.extract_auth(&materialized).is_none());
    }

    #[test]
    fn test_codex_route_target_provider_uses_desktop_oauth_for_builtin_official_seed() {
        let router = create_provider(json!({
            "codexNativeAuthPassthrough": false,
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.6"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "provider_config" }
                    }
                }],
                "defaultRouteId": "router-codex-official"
            }
        }));
        let mut target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        target.category = Some("official".to_string());

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.6" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(
            materialized.settings_config["codexNativeAuthPassthrough"],
            true
        );
        assert!(materialized
            .meta
            .as_ref()
            .and_then(|meta| meta.provider_type.as_deref())
            .is_none());
        assert!(CodexAdapter::new().extract_auth(&materialized).is_none());
    }

    #[test]
    fn test_codex_route_target_provider_treats_local_proxy_official_as_managed_oauth() {
        let adapter = CodexAdapter::new();
        let router = create_provider(json!({
            "auth": {
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "router-managed-access-token"
                }
            },
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                }]
            }
        }));
        let target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "auth": {
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "access_token": "stale-access-token"
                    }
                },
                "base_url": "http://127.0.0.1:15721/v1",
                "config": "model_provider = \"codex_model_router_v2\"\n[model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
            }),
            None,
        );

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.5" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(
            materialized
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            adapter.extract_base_url(&materialized).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.extract_auth(&materialized).unwrap().strategy,
            AuthStrategy::CodexOAuth
        );
    }

    #[test]
    fn test_codex_route_target_provider_treats_polluted_official_as_managed_oauth() {
        let adapter = CodexAdapter::new();
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "targetProviderId": "codex-official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                }]
            }
        }));
        let mut target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "base_url": "https://relay.example.com/v1",
                "apiKey": "sk-third-party",
                "auth": {
                    "OPENAI_API_KEY": "sk-third-party"
                },
                "model": "gpt-5.5"
            }),
            None,
        );
        target.category = Some("official".to_string());

        let routed = resolve_codex_model_routed_provider(&router, &json!({ "model": "gpt-5.5" }))
            .expect("official route");
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        assert_eq!(
            materialized
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert!(materialized.settings_config.get("base_url").is_none());
        assert!(materialized.settings_config.get("apiKey").is_none());
        assert_eq!(
            adapter.extract_base_url(&materialized).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.extract_auth(&materialized).unwrap().strategy,
            AuthStrategy::CodexOAuth
        );
        assert!(!should_convert_codex_responses_to_chat(
            &materialized,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_model_route_supports_prefix_matching() {
        let provider = create_provider(json!({
            "modelRoutes": [
                {
                    "id": "qwen",
                    "name": "Qwen",
                    "modelPrefixes": ["qwen3."],
                    "base_url": "https://www.matrixminecraft.cn:24443/vllm/v1",
                    "wireApi": "chat",
                    "auth": { "OPENAI_API_KEY": "vllm-local" }
                }
            ]
        }));

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen route");

        assert_eq!(routed.name, "Qwen");
        assert_eq!(routed.settings_config["model"], "qwen3.6");
        assert_eq!(
            routed.settings_config["base_url"],
            "https://www.matrixminecraft.cn:24443/vllm/v1"
        );
    }

    #[test]
    fn test_codex_model_route_overrides_chat_reasoning_config() {
        let provider = create_provider(json!({
            "modelRoutes": [
                {
                    "id": "qwen",
                    "name": "Qwen",
                    "models": ["qwen3.6"],
                    "base_url": "https://www.matrixminecraft.cn:24443/vllm/v1",
                    "wire_api": "chat",
                    "codexChatReasoning": {
                        "supportsThinking": true,
                        "supportsEffort": false,
                        "thinkingParam": "enable_thinking",
                        "effortParam": "none",
                        "minOutputTokens": 2048,
                        "outputFormat": "reasoning_content"
                    }
                }
            ]
        }));

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen route");
        let config = resolve_codex_chat_reasoning_config(&routed, &json!({ "model": "qwen3.6" }))
            .expect("route reasoning config");

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.effort_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(QWEN_VLLM_MIN_OUTPUT_TOKENS));
        assert_eq!(config.default_output_tokens, None);
    }

    #[test]
    fn test_codex_model_route_overrides_cache_config() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [{
                    "id": "routing-deepseek",
                    "match": { "models": ["deepseek-chat"] },
                    "upstream": {
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    },
                    "capabilities": {
                        "codexCache": {
                            "cacheMode": "deepseek_context_cache",
                            "usageFields": [
                                "usage.prompt_cache_hit_tokens",
                                "usage.prompt_cache_miss_tokens"
                            ]
                        }
                    }
                }],
                "enabled": true
            }
        }));

        let routed =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "deepseek-chat" }))
                .expect("deepseek route");
        let config = resolve_codex_cache_config(&routed, &json!({ "model": "deepseek-chat" }));

        assert_eq!(config.cache_mode.as_deref(), Some("deepseek_context_cache"));
        assert_ne!(config.supports_prompt_cache_key, Some(true));
        assert_eq!(
            config.usage_fields,
            vec![
                "usage.prompt_cache_hit_tokens".to_string(),
                "usage.prompt_cache_miss_tokens".to_string()
            ]
        );
    }

    #[test]
    fn test_qwen_vllm_route_infers_thinking_without_default_output_budget() {
        let provider = create_provider(json!({
            "modelRoutes": [
                {
                    "id": "qwen",
                    "name": "Qwen",
                    "models": ["qwen3.6"],
                    "base_url": "https://www.matrixminecraft.cn:24443/vllm/v1",
                    "wire_api": "chat"
                }
            ]
        }));

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen route");
        let config = resolve_codex_chat_reasoning_config(&routed, &json!({ "model": "qwen3.6" }))
            .expect("inferred qwen vllm reasoning config");

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.effort_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(QWEN_VLLM_MIN_OUTPUT_TOKENS));
        assert_eq!(config.default_output_tokens, None);
    }

    #[test]
    fn test_qwen_vllm_explicit_stale_reasoning_keeps_inferred_defaults() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "qwen_local"
model = "qwen3.6"

[model_providers.qwen_local]
name = "Qwen Local"
base_url = "https://www.matrixminecraft.cn:24443/vllm/v1"
wire_api = "chat"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("thinking".to_string()),
                effort_param: Some("none".to_string()),
                effort_value_mode: None,
                min_output_tokens: None,
                default_output_tokens: None,
                output_format: Some("reasoning_content".to_string()),
                disable_contract: false,
            }),
            ..Default::default()
        });

        let config = resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen vllm reasoning config");

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.effort_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(QWEN_VLLM_MIN_OUTPUT_TOKENS));
        assert_eq!(config.default_output_tokens, None);
    }

    #[test]
    fn test_qwen_vllm_retired_auto_default_budget_is_cleared() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "qwen_local"
model = "qwen3.6"

[model_providers.qwen_local]
name = "Qwen Local"
base_url = "https://www.matrixminecraft.cn:24443/vllm/v1"
wire_api = "chat"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("thinking".to_string()),
                effort_param: Some("none".to_string()),
                effort_value_mode: None,
                min_output_tokens: Some(QWEN_VLLM_MIN_OUTPUT_TOKENS),
                default_output_tokens: Some(RETIRED_QWEN_VLLM_DEFAULT_OUTPUT_TOKENS),
                output_format: Some("reasoning_content".to_string()),
                disable_contract: false,
            }),
            ..Default::default()
        });

        let config = resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen vllm reasoning config");

        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(QWEN_VLLM_MIN_OUTPUT_TOKENS));
        assert_eq!(config.default_output_tokens, None);
    }

    #[test]
    fn test_qwen_vllm_explicit_larger_budget_is_preserved() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "qwen_local"
model = "qwen3.6"

[model_providers.qwen_local]
name = "Qwen Local"
base_url = "https://www.matrixminecraft.cn:24443/vllm/v1"
wire_api = "chat"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(false),
                thinking_param: Some("enable_thinking".to_string()),
                effort_param: Some("none".to_string()),
                effort_value_mode: None,
                min_output_tokens: Some(4096),
                default_output_tokens: Some(65_536),
                output_format: Some("reasoning_content".to_string()),
                disable_contract: false,
            }),
            ..Default::default()
        });

        let config = resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "qwen3.6" }))
            .expect("qwen vllm reasoning config");

        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(4096));
        assert_eq!(config.default_output_tokens, Some(65_536));
    }

    #[test]
    fn test_codex_model_route_uses_codex_routing_first() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [{
                    "id": "routing-deepseek",
                    "match": {
                        "models": ["deepseek-v4-flash"]
                    },
                    "label": "DeepSeek Routing",
                    "baseUrl": "https://routing.deepseek.example",
                    "apiFormat": "chat",
                    "upstream": {
                        "modelMap": {
                            "deepseek-v4-flash": "deepseek-upstream-v4-flash"
                        }
                    },
                    "capabilities": {
                        "textOnly": true,
                        "image": {
                            "supported": false
                        }
                    }
                }],
                "enabled": true
            },
            "codexModelRoutes": [{
                "id": "legacy",
                "name": "Legacy DeepSeek",
                "models": ["deepseek-v4-flash"],
                "base_url": "https://legacy.deepseek.example",
                "wire_api": "chat"
            }]
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("routing should resolve");

        assert_eq!(routed.name, "DeepSeek Routing");
        assert_eq!(routed.id, "test::route::routing-deepseek");
        assert_eq!(
            routed.settings_config["base_url"],
            "https://routing.deepseek.example"
        );
        assert_eq!(
            routed.settings_config["model"],
            "deepseek-upstream-v4-flash"
        );
        assert_eq!(routed.settings_config["apiFormat"], "openai_chat");
        assert_eq!(
            codex_provider_text_only_input(&routed),
            Some(true),
            "route-level textOnly should be preserved in routed provider settings"
        );
        assert_eq!(
            routed
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_chat")
        );
    }

    #[test]
    fn test_codex_route_unmatched_model_does_not_use_default_route() {
        let provider = create_provider(json!({
            "codexRouting": {
                "defaultRouteId": "fallback",
                "routes": [
                    {
                        "id": "fallback",
                        "enabled": true,
                        "match": { "prefixes": ["qwen"] },
                        "label": "Qwen Fallback",
                        "base_url": "https://fallback.example"
                    },
                    {
                        "id": "disabled",
                        "enabled": false,
                        "match": { "models": ["does-not-match"] },
                        "base_url": "https://disabled.example"
                    }
                ],
                "enabled": true
            }
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        );

        assert!(
            routed.is_none(),
            "an unmatched model must fail closed instead of using defaultRouteId"
        );
    }

    #[test]
    fn test_codex_route_unmatched_model_does_not_use_first_enabled_candidate() {
        let provider = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "disabled-first",
                        "enabled": false,
                        "match": { "models": ["disabled"] },
                        "base_url": "https://disabled.example"
                    },
                    {
                        "id": "first-enabled",
                        "match": { "models": ["qwen3.6"] },
                        "base_url": "https://first-enabled.example"
                    },
                    {
                        "id": "second-enabled",
                        "match": { "models": ["deepseek-v4-flash"] },
                        "base_url": "https://second-enabled.example"
                    }
                ]
            }
        }));

        let routed =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "unmatched-model" }));

        assert!(
            routed.is_none(),
            "an unmatched model must fail closed instead of using the first enabled route"
        );
    }

    #[test]
    fn include_route_prefix_does_not_escape_selection() {
        let provider = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "official",
                    "enabled": true,
                    "matchPrefixes": ["gpt"],
                    "modelSelection": {
                        "mode": "include",
                        "models": ["gpt-5.6-sol", "gpt-5.6-luna"]
                    },
                    "base_url": "https://official.example"
                }]
            }
        }));

        let excluded =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.4" }));
        assert!(
            excluded.is_none(),
            "a coarse prefix must not route a model excluded by include selection"
        );

        let included =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.6-sol" }))
                .expect("an included model remains routable");
        assert_eq!(included.id, "test::route::official");
    }

    #[test]
    fn test_codex_model_route_accepts_legacy_array_codex_routing() {
        let provider = create_provider(json!({
            "codexRouting": [
                {
                    "id": "router-codex-official",
                    "label": "OpenAI Official",
                    "providerId": "codex-official",
                    "models": ["gpt-5.5"],
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                },
                {
                    "id": "router-deepseek",
                    "label": "DeepSeek",
                    "providerId": "codex-deepseek",
                    "modelPrefixes": ["deepseek-"],
                    "upstream": {
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    }
                }
            ]
        }));

        let gpt_route =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.5" }))
                .expect("legacy array gpt route");
        let deepseek_route = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("legacy array deepseek route");

        assert_eq!(gpt_route.id, "test::route::router-codex-official");
        assert_eq!(
            codex_route_target_provider_id(&gpt_route),
            Some("codex-official")
        );
        assert_eq!(deepseek_route.id, "test::route::router-deepseek");
        assert_eq!(
            codex_route_target_provider_id(&deepseek_route),
            Some("codex-deepseek")
        );
    }

    #[test]
    fn test_codex_router_returns_only_the_matched_route() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "official",
                        "label": "Official",
                        "match": { "models": ["gpt-5.5"], "prefixes": ["gpt-"] },
                        "upstream": {
                            "baseUrl": "https://chatgpt.com/backend-api/codex",
                            "apiFormat": "openai_responses",
                            "auth": { "source": "managed_codex_oauth" },
                            "modelMap": { "gpt-5.5": "gpt-5.5" }
                        }
                    },
                    {
                        "id": "deepseek",
                        "label": "DeepSeek",
                        "match": { "models": ["deepseek-v4-flash"], "prefixes": ["deepseek-"] },
                        "upstream": {
                            "baseUrl": "https://api.deepseek.com",
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" },
                            "modelMap": { "deepseek-v4-flash": "deepseek-v4-flash" }
                        }
                    }
                ],
                "enabled": true
            }
        }));

        let routed =
            resolve_codex_model_routed_providers(&provider, &json!({ "model": "gpt-5.5" }));

        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].id, "test::route::official");
        assert_eq!(routed[0].settings_config["model"], "gpt-5.5");
        assert_eq!(routed[0].settings_config["codexResolvedRouteMatched"], true);
    }

    #[test]
    fn test_codex_router_duplicate_exact_routes_remain_order_dependent() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "relay",
                        "label": "Relay GPT",
                        "targetProviderId": "relay-provider",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": {
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" }
                        }
                    },
                    {
                        "id": "official",
                        "label": "OpenAI Official",
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "managed_codex_oauth" }
                        }
                    }
                ],
                "enabled": true
            }
        }));

        let routed =
            resolve_codex_model_routed_providers(&provider, &json!({ "model": "gpt-5.5" }));

        assert_eq!(routed.len(), 1);
        assert_eq!(
            routed[0].id, "test::route::relay",
            "相同可见模型名没有额外选择信息，只能按 route 顺序命中第一条；前端保存/同步必须生成唯一别名"
        );
        assert_eq!(routed[0].settings_config["codexResolvedRouteMatched"], true);
    }

    #[test]
    fn test_codex_router_prefers_exact_route_over_earlier_prefix_route() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "official",
                        "label": "OpenAI Official",
                        "match": { "models": ["gpt-5.5"], "prefixes": ["gpt-"] },
                        "upstream": {
                            "baseUrl": "https://chatgpt.com/backend-api/codex",
                            "apiFormat": "openai_responses",
                            "auth": { "source": "managed_codex_oauth" }
                        }
                    },
                    {
                        "id": "aggregate",
                        "label": "Aggregate Relay",
                        "match": { "models": ["gpt-5.5-pro"], "prefixes": ["gpt-5.5-pro"] },
                        "upstream": {
                            "baseUrl": "https://relay.example/v1",
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" },
                            "modelMap": { "gpt-5.5-pro": "gpt-5.5-pro" }
                        }
                    }
                ],
                "enabled": true
            }
        }));

        let routed =
            resolve_codex_model_routed_providers(&provider, &json!({ "model": "gpt-5.5-pro" }));

        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].id, "test::route::aggregate");
        assert_eq!(routed[0].settings_config["codexResolvedRouteMatched"], true);
    }

    #[test]
    fn test_codex_route_resolver_prefers_exact_route_over_earlier_prefix_route() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "official",
                        "match": { "models": ["gpt-5.5"], "prefixes": ["gpt-"] },
                        "base_url": "https://chatgpt.com/backend-api/codex"
                    },
                    {
                        "id": "aggregate",
                        "match": { "models": ["gpt-5.5-pro"] },
                        "base_url": "https://relay.example/v1"
                    }
                ],
                "enabled": true
            }
        }));

        let route = resolve_codex_route(&provider, "gpt-5.5-pro").expect("aggregate exact route");

        assert_eq!(
            route.get("id").and_then(|value| value.as_str()),
            Some("aggregate")
        );
    }

    #[test]
    fn test_codex_legacy_router_returns_only_best_route() {
        let provider = create_provider(json!({
            "codexRouting": [
                {
                    "id": "official",
                    "label": "OpenAI Official",
                    "models": ["gpt-5.5"],
                    "modelPrefixes": ["gpt-"],
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                },
                {
                    "id": "aggregate",
                    "label": "Aggregate Relay",
                    "models": ["gpt-5.5-pro"],
                    "upstream": {
                        "baseUrl": "https://relay.example/v1",
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    }
                }
            ]
        }));

        let routed =
            resolve_codex_model_routed_providers(&provider, &json!({ "model": "gpt-5.5-pro" }));

        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].id, "test::route::aggregate");
    }

    #[test]
    fn test_codex_route_skips_disabled_matches() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "disabled",
                        "enabled": false,
                        "match": { "models": ["deepseek-v4-flash"] },
                        "base_url": "https://disabled.example"
                    },
                    {
                        "id": "enabled",
                        "match": { "models": ["deepseek-v4-flash"] },
                        "base_url": "https://enabled.example"
                    }
                ],
                "enabled": true
            }
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("fallback to enabled route");

        assert_eq!(routed.id, "test::route::enabled");
        assert_eq!(
            routed.settings_config["base_url"],
            "https://enabled.example"
        );
    }

    /// 验证旧 catalog 中已停用 route 的 alias 不会静默回退到官方默认 route。
    #[test]
    fn test_codex_disabled_stale_alias_does_not_fall_back_to_official_default() {
        let provider = create_provider(json!({
            "codexRouting": {
                "defaultRouteId": "official",
                "routes": [
                    {
                        "id": "official",
                        "enabled": true,
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "managed_codex_oauth" }
                        }
                    },
                    {
                        "id": "relay",
                        "enabled": false,
                        "match": { "models": ["deepseek-v4-flash-relay"] },
                        "upstream": {
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" }
                        }
                    }
                ],
                "enabled": true
            }
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash-relay" }),
        );

        assert!(
            routed.is_none(),
            "stale alias from a disabled route must fail closed instead of using official quota"
        );
    }

    /// 验证同一 router 在连续请求中始终按当前 body.model 重新选路。
    #[test]
    fn test_codex_same_session_model_switch_re_resolves_route_per_request() {
        let provider = create_provider(json!({
            "codexRouting": {
                "routes": [
                    {
                        "id": "official",
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "managed_codex_oauth" }
                        }
                    },
                    {
                        "id": "relay",
                        "targetProviderId": "relay-provider",
                        "match": { "models": ["deepseek-v4-flash-relay"] },
                        "upstream": {
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" },
                            "modelMap": {
                                "deepseek-v4-flash-relay": "deepseek-v4-flash"
                            }
                        }
                    }
                ],
                "enabled": true
            }
        }));

        let official =
            resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.5" }))
                .expect("official request should resolve");
        let relay = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash-relay" }),
        )
        .expect("relay request should resolve");

        assert_eq!(
            codex_route_target_provider_id(&official),
            Some("codex-official")
        );
        assert_eq!(
            codex_route_target_provider_id(&relay),
            Some("relay-provider")
        );
        assert_eq!(
            relay.settings_config["codexResolvedUpstreamModelOverride"],
            "deepseek-v4-flash"
        );
    }

    #[test]
    fn test_codex_route_managed_codex_oauth_keeps_auth_in_meta() {
        let mut provider = create_provider(json!({
            "codexRouting": {
                "routes": [{
                    "id": "codex_oauth",
                    "label": "ChatGPT OAuth Route",
                    "match": { "models": ["gpt-5.5"] },
                    "auth": {
                        "source": "managed_codex_oauth",
                        "account_id": "acct_123"
                    },
                    "base_url": "https://chatgpt.com/backend-api/codex"
                }],
                "enabled": true
            }
        }));
        provider.meta = Some(ProviderMeta::default());

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.5" }))
            .expect("managed route");

        let meta = routed.meta.as_ref().expect("meta");
        assert_eq!(meta.provider_type.as_deref(), Some("codex_oauth"));
        assert_eq!(
            meta.auth_binding
                .as_ref()
                .and_then(|binding| binding.auth_provider.as_deref()),
            Some("codex_oauth")
        );
        assert!(routed
            .meta
            .as_ref()
            .and_then(|m| m.auth_binding.as_ref())
            .is_some());
        assert!(
            routed.settings_config.get("auth").is_none(),
            "managed auth route should not inline raw auth into settings"
        );
    }

    #[test]
    fn test_codex_route_managed_auth_ignores_stale_api_key() {
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": "sk-provider-key"
            },
            "codexRouting": {
                "routes": [{
                    "id": "codex_oauth",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "baseUrl": "https://chatgpt.com/backend-api/codex",
                        "apiFormat": "responses",
                        "auth": {
                            "source": "managed_codex_oauth",
                            "accountId": "acct_123"
                        },
                        "apiKey": "sk-stale-route-key"
                    }
                }],
                "enabled": true
            }
        }));
        provider.meta = Some(ProviderMeta::default());

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.5" }))
            .expect("managed route");
        let auth = adapter
            .extract_auth(&routed)
            .expect("managed route should use Codex OAuth auth strategy");

        assert_eq!(auth.strategy, AuthStrategy::CodexOAuth);
        assert_ne!(auth.api_key, "sk-stale-route-key");
        assert_eq!(routed.settings_config.get("apiKey"), None);
        assert_eq!(routed.settings_config.get("auth"), None);
    }

    #[test]
    fn test_codex_route_provider_config_auth_preserves_provider_key() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": "sk-provider-key"
            },
            "codexRouting": {
                "routes": [{
                    "id": "deepseek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.example",
                        "apiFormat": "chat",
                        "auth": { "source": "provider_config" }
                    }
                }],
                "enabled": true
            }
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("provider_config route");
        let auth = adapter
            .extract_auth(&routed)
            .expect("provider auth should remain usable");

        assert_eq!(auth.api_key, "sk-provider-key");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
        assert_eq!(
            routed.settings_config.get("auth"),
            provider.settings_config.get("auth")
        );
    }

    #[test]
    fn test_codex_route_provider_config_api_key_overrides_provider_key() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": "sk-provider-key"
            },
            "codexRouting": {
                "routes": [{
                    "id": "deepseek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.example",
                        "apiFormat": "chat",
                        "auth": { "source": "provider_config" },
                        "apiKey": "sk-route-key"
                    }
                }],
                "enabled": true
            }
        }));

        let routed = resolve_codex_model_routed_provider(
            &provider,
            &json!({ "model": "deepseek-v4-flash" }),
        )
        .expect("provider_config route");
        let auth = adapter
            .extract_auth(&routed)
            .expect("route api key should be usable");

        assert_eq!(auth.api_key, "sk-route-key");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn test_codex_adapter_supports_routed_codex_oauth_provider() {
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "codexModelRoutes": [
                {
                    "id": "openai",
                    "models": ["gpt-5.5"],
                    "wire_api": "openai_responses",
                    "providerType": "codex_oauth"
                }
            ]
        }));
        provider.meta = Some(ProviderMeta::default());

        let routed = resolve_codex_model_routed_provider(&provider, &json!({ "model": "gpt-5.5" }))
            .expect("openai route");
        let auth = adapter.extract_auth(&routed).expect("codex oauth auth");

        assert_eq!(
            adapter.extract_base_url(&routed).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.build_url(&adapter.extract_base_url(&routed).unwrap(), "/v1/responses"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(auth.strategy, AuthStrategy::CodexOAuth);
        assert!(!should_convert_codex_responses_to_chat(
            &routed,
            "/responses"
        ));
    }

    #[test]
    fn test_codex_adapter_treats_legacy_empty_official_backup_as_managed_oauth() {
        let adapter = CodexAdapter::new();
        let mut provider = Provider::with_id(
            "legacy-official-backup".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "auth": {},
                "config": null
            }),
            None,
        );
        provider.category = Some("official".to_string());

        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            adapter.extract_auth(&provider).unwrap().strategy,
            AuthStrategy::CodexOAuth
        );
    }

    #[test]
    fn test_extract_base_url_direct() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "base_url": "https://api.openai.com/v1"
        }));

        let url = adapter.extract_base_url(&provider).unwrap();
        assert_eq!(url, "https://api.openai.com/v1");
    }

    #[test]
    fn test_extract_base_url_direct_aliases() {
        let adapter = CodexAdapter::new();
        for settings in [
            json!({ "baseURL": "https://gateway.example/v1/" }),
            json!({ "baseUrl": "https://gateway.example/v1/" }),
        ] {
            let provider = create_provider(settings);
            assert_eq!(
                adapter.extract_base_url(&provider).unwrap(),
                "https://gateway.example/v1"
            );
        }
    }

    #[test]
    fn test_extract_base_url_direct_alias_precedence() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "base_url": "https://snake.example/v1",
            "baseURL": "https://upper.example/v1",
            "baseUrl": "https://camel.example/v1"
        }));
        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            "https://snake.example/v1"
        );

        let provider = create_provider(json!({
            "baseURL": "https://upper.example/v1",
            "baseUrl": "https://camel.example/v1"
        }));
        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            "https://upper.example/v1"
        );
    }

    #[test]
    fn test_extract_base_url_skips_blank_direct_aliases() {
        let adapter = CodexAdapter::new();
        for settings in [
            json!({
                "base_url": "",
                "baseURL": "https://gateway.example/v1"
            }),
            json!({
                "base_url": " \t",
                "baseURL": "",
                "baseUrl": "https://gateway.example/v1"
            }),
        ] {
            let provider = create_provider(settings);
            assert_eq!(
                adapter.extract_base_url(&provider).unwrap(),
                "https://gateway.example/v1"
            );
        }
    }

    #[test]
    fn test_extract_base_url_skips_blank_direct_aliases_for_config_fallback() {
        let adapter = CodexAdapter::new();
        for config in [
            json!({ "base_url": "https://selected.example/v1/" }),
            json!(
                r#"model_provider = "selected"

[model_providers.inactive]
base_url = "https://inactive.example/v1"

[model_providers.selected]
base_url = "https://selected.example/v1/"
"#
            ),
        ] {
            let provider = create_provider(json!({
                "base_url": "",
                "baseURL": " \t",
                "baseUrl": "",
                "config": config
            }));
            assert_eq!(
                adapter.extract_base_url(&provider).unwrap(),
                "https://selected.example/v1"
            );
        }
    }

    #[test]
    fn test_extract_auth_from_auth_field() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": "sk-test-key-12345678"
            }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-test-key-12345678");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn test_extract_auth_falls_back_to_config_bearer_when_auth_key_empty() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "auth": {
                "OPENAI_API_KEY": ""
            },
            "config": r#"model_provider = "custom"

[model_providers.custom]
experimental_bearer_token = "sk-config-key"
"#
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-config-key");
        assert_eq!(auth.strategy, AuthStrategy::Bearer);
    }

    #[test]
    fn test_extract_auth_from_env() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "env": {
                "OPENAI_API_KEY": "sk-env-key-12345678"
            }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.api_key, "sk-env-key-12345678");
    }

    #[test]
    fn test_extract_base_url_uses_active_model_provider_only() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "config": r#"
model_provider = "openai"

[model_providers.router]
name = "Inactive Router"
base_url = "http://127.0.0.1:15721/v1"

[mcp_servers.local]
base_url = "http://localhost:15722"

[model_providers.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
wire_api = "responses"
"#
        }));

        let base_url = adapter.extract_base_url(&provider).unwrap();
        assert_eq!(base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn test_extract_base_url_uses_openai_base_url_for_builtin_openai() {
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "config": r#"
model_provider = "openai"
openai_base_url = "http://127.0.0.1:15721/v1"

[model_providers.router]
name = "Inactive Router"
base_url = "http://127.0.0.1:9999/v1"
"#
        }));

        let base_url = adapter.extract_base_url(&provider).unwrap();
        assert_eq!(base_url, "http://127.0.0.1:15721/v1");
    }

    #[test]
    fn test_build_url() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://api.openai.com/v1", "/responses");
        assert_eq!(url, "https://api.openai.com/v1/responses");
    }

    // ==================== anthropic upstream detection ====================

    #[test]
    fn test_uses_anthropic_from_settings_api_format() {
        let provider = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(codex_provider_uses_anthropic(&provider));

        let provider = create_provider(json!({ "api_format": "anthropic_messages" }));
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_uses_anthropic_from_meta_api_format() {
        let mut provider = create_provider(json!({}));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("anthropic".to_string()),
            ..Default::default()
        });
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_uses_anthropic_from_toml_wire_api() {
        let provider = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
wire_api = "anthropic"
"#
        }));
        assert!(codex_provider_uses_anthropic(&provider));
    }

    #[test]
    fn test_anthropic_false_for_chat_and_responses() {
        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert!(!codex_provider_uses_anthropic(&chat));
        let responses = create_provider(json!({ "apiFormat": "openai_responses" }));
        assert!(!codex_provider_uses_anthropic(&responses));
    }

    #[test]
    fn test_anthropic_and_chat_are_mutually_exclusive() {
        let anth = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(codex_provider_uses_anthropic(&anth));
        assert!(!codex_provider_uses_chat_completions(&anth));

        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert!(codex_provider_uses_chat_completions(&chat));
        assert!(!codex_provider_uses_anthropic(&chat));
    }

    #[test]
    fn test_should_convert_responses_to_anthropic_path_guard() {
        let provider = create_provider(json!({ "apiFormat": "anthropic" }));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/responses"
        ));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/v1/responses/compact"
        ));
        assert!(should_convert_codex_responses_to_anthropic(
            &provider,
            "/responses?x=1"
        ));
        assert!(!should_convert_codex_responses_to_anthropic(
            &provider,
            "/chat/completions"
        ));
    }

    #[test]
    fn test_resolve_catalog_profile_matches_router() {
        use crate::codex_config::CodexCatalogToolProfile;

        // Anthropic declared only via TOML wire_api (no meta.api_format) must still
        // resolve to the Anthropic catalog profile — this is the routing/catalog
        // divergence that let apply_patch leak through.
        let toml_anthropic = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
wire_api = "anthropic"
"#
        }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&toml_anthropic),
            CodexCatalogToolProfile::Anthropic
        );

        // Anthropic via settings apiFormat.
        let settings_anthropic = create_provider(json!({ "apiFormat": "anthropic" }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&settings_anthropic),
            CodexCatalogToolProfile::Anthropic
        );

        // Native openai_responses (meta) → NativeResponses; chat → ProxyChat.
        let mut native = create_provider(json!({}));
        native.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        assert_eq!(
            resolve_codex_catalog_tool_profile(&native),
            CodexCatalogToolProfile::NativeResponses
        );

        let chat = create_provider(json!({ "apiFormat": "openai_chat" }));
        assert_eq!(
            resolve_codex_catalog_tool_profile(&chat),
            CodexCatalogToolProfile::ProxyChat
        );
    }

    #[test]
    fn zhipu_native_responses_maps_original_image_detail_to_high() {
        let provider = create_provider(json!({
            "config": "model_provider = \"zhipu\"\nmodel = \"glm-5.4\"\n\n[model_providers.zhipu]\nname = \"Zhipu GLM\"\nbase_url = \"https://open.bigmodel.cn/api/v1\"\nwire_api = \"responses\"\n"
        }));
        let mut body = json!({
            "model": "glm-5.4",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "look"},
                        {"type": "input_image", "image_url": "data:image/jpeg;base64,AA==", "detail": "original"}
                    ]
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_a",
                    "output": [{"type": "input_image", "image_url": "data:image/jpeg;base64,AA==", "detail": "original"}]
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_b",
                    "output": [{"type": "input_image", "image_url": "data:image/jpeg;base64,AA==", "detail": "low"}]
                }
            ]
        });

        assert!(apply_zhipu_native_responses_request_compat(
            &provider, &mut body
        ));

        assert_eq!(body["input"][0]["content"][1]["detail"], "high");
        assert_eq!(body["input"][1]["output"][0]["detail"], "high");
        assert_eq!(body["input"][2]["output"][0]["detail"], "low");
        assert!(!apply_zhipu_native_responses_request_compat(
            &provider, &mut body
        ));
    }

    #[test]
    fn original_image_detail_is_untouched_outside_zhipu_native_responses() {
        for config in [
            "model_provider = \"relay\"\nmodel = \"glm-5.4\"\n\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\n",
            "model_provider = \"zhipu\"\nmodel = \"glm-5.4\"\n\n[model_providers.zhipu]\nname = \"Zhipu GLM\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nwire_api = \"chat\"\n",
        ] {
            let provider = create_provider(json!({ "config": config }));
            let mut body = json!({
                "model": "glm-5.4",
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_image", "image_url": "data:image/jpeg;base64,AA==", "detail": "original"}]
                }]
            });

            assert!(!apply_zhipu_native_responses_request_compat(&provider, &mut body));
            assert_eq!(body["input"][0]["content"][0]["detail"], "original");
        }
    }

    #[test]
    fn zhipu_native_responses_endpoint_overrides_stale_chat_metadata() {
        use crate::codex_config::CodexCatalogToolProfile;

        let provider = |base_url: &str| {
            let mut provider = create_provider(json!({
                "config": format!(
                    "model_provider = \"zhipu\"\nmodel = \"glm-5.3\"\n\n[model_providers.zhipu]\nname = \"Zhipu GLM\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\n"
                )
            }));
            provider.meta = Some(crate::provider::ProviderMeta {
                api_format: Some("openai_chat".to_string()),
                ..Default::default()
            });
            provider
        };

        for base_url in ["https://open.bigmodel.cn/api/v1", "https://api.z.ai/api/v1"] {
            let native = provider(base_url);
            let decision = explain_codex_responses_upstream_protocol(&native);
            assert_eq!(
                decision.protocol,
                CodexResponsesUpstreamProtocol::Responses,
                "{base_url}"
            );
            assert_eq!(decision.source, "native_responses_url", "{base_url}");
            assert_eq!(
                resolve_codex_catalog_tool_profile(&native),
                CodexCatalogToolProfile::NativeResponses,
                "{base_url}"
            );
        }

        for base_url in [
            "https://open.bigmodel.cn/api/coding/paas/v4",
            "https://open.bigmodel.cn/api/paas/v4",
            "https://api.z.ai/api/coding/paas/v4",
            "https://api.xyz.ai/api/v1",
        ] {
            let chat = provider(base_url);
            assert_eq!(
                explain_codex_responses_upstream_protocol(&chat).protocol,
                CodexResponsesUpstreamProtocol::Chat,
                "{base_url}"
            );
            assert_eq!(
                resolve_codex_catalog_tool_profile(&chat),
                CodexCatalogToolProfile::ProxyChat,
                "{base_url}"
            );
        }
    }

    #[test]
    fn borrowed_upstream_model_resolution_preserves_native_and_converted_precedence() {
        let catalog = json!({"models":[{
            "model":"public-model", "aliases":["alias-model"], "upstreamModel":"wire-model"
        }]});
        let cases = [
            (
                "catalog",
                json!({"model":"default-model", "modelCatalog":catalog}),
                Some(json!("public-model")),
                Some("wire-model"),
                Some("wire-model"),
            ),
            (
                "alias",
                json!({"model":"default-model", "modelCatalog":catalog}),
                Some(json!("  ALIAS-MODEL  ")),
                Some("wire-model"),
                Some("wire-model"),
            ),
            (
                "override",
                json!({"model":"default-model", "modelCatalog":catalog, "codexResolvedUpstreamModelOverride":" route-model "}),
                Some(json!("public-model")),
                Some("route-model"),
                Some("route-model"),
            ),
            (
                "unmatched",
                json!({"model":"default-model", "modelCatalog":catalog, "codexResolvedRouteMatched":false, "codexResolvedUpstreamModelOverride":"route-model"}),
                Some(json!("public-model")),
                Some("default-model"),
                Some("route-model"),
            ),
            (
                "unmatched catalog",
                json!({"model":"default-model", "modelCatalog":catalog, "codexResolvedRouteMatched":false}),
                Some(json!("public-model")),
                Some("default-model"),
                Some("wire-model"),
            ),
            (
                "disabled",
                json!({"model":"default-model", "modelCatalog":{"models":[{"model":"public-model", "enabled":false}]}, "codexResolvedRouteMatched":false, "codexResolvedUpstreamModelOverride":"route-model"}),
                Some(json!("public-model")),
                None,
                None,
            ),
            (
                "ambiguous",
                json!({"model":"default-model", "modelCatalog":{"models":[{"model":"a", "aliases":["alias-model"]},{"model":"b", "aliases":["alias-model"]}]}, "codexResolvedUpstreamModelOverride":"route-model"}),
                Some(json!("alias-model")),
                None,
                None,
            ),
            (
                "missing",
                json!({"model":"default-model"}),
                None,
                Some("default-model"),
                None,
            ),
            (
                "nonstring",
                json!({"model":"default-model"}),
                Some(json!(42)),
                Some("default-model"),
                None,
            ),
            (
                "empty",
                json!({"model":"default-model"}),
                Some(json!(" ")),
                Some("default-model"),
                None,
            ),
            (
                "missing with override",
                json!({"model":"default-model", "codexResolvedUpstreamModelOverride":"route-model"}),
                None,
                Some("route-model"),
                Some("route-model"),
            ),
            (
                "toml default",
                json!({"config":"model = \"toml-model\"\n"}),
                Some(json!("unknown-model")),
                Some("toml-model"),
                None,
            ),
            (
                "empty canonical catalog",
                json!({"model":"default-model", "modelCatalog":{"models":[]}, "model_catalog":{"models":[{"model":"public-model", "upstreamModel":"stale-model"}]}}),
                Some(json!("public-model")),
                Some("default-model"),
                None,
            ),
            (
                "no mapping",
                json!({}),
                Some(json!("public-model")),
                None,
                None,
            ),
        ];
        for (name, config, requested, converted_expected, native_expected) in cases {
            let provider = create_provider(config);
            let mut original = json!({"input":[{"role":"user", "content":"preserved history"}], "tools":[{"type":"web_search"}]});
            if let Some(requested) = requested {
                original["model"] = requested;
            }
            let borrowed = resolve_codex_upstream_model(
                &provider,
                original.get("model").and_then(JsonValue::as_str),
            );
            assert_eq!(borrowed.as_deref(), converted_expected, "{name}");
            let mut converted = original.clone();
            assert_eq!(
                apply_codex_upstream_model(&provider, &mut converted),
                borrowed,
                "{name}"
            );
            let mut expected = original.clone();
            if let Some(model) = converted_expected {
                expected["model"] = json!(model);
            }
            assert_eq!(converted, expected, "converted {name}");
            let mut native = original.clone();
            assert_eq!(
                apply_codex_request_upstream_model(&provider, &mut native).as_deref(),
                native_expected,
                "native {name}"
            );
            if let Some(model) = native_expected {
                original["model"] = json!(model);
            }
            assert_eq!(native, original, "native payload {name}");
        }
    }

    #[test]
    fn test_apply_codex_upstream_model_preserves_one_m_catalog_model() {
        // Regression for the [1m] path: a request model carrying the [1m] marker must
        // match its catalog entry and be preserved (not overridden by the provider
        // default) so the transform can later strip [1m] and emit the context-1m beta.
        // This only works because the forwarder no longer strips [1m] before this call
        // on the Anthropic path.
        let provider = create_provider(json!({
            "config": r#"model_provider = "custom"
model = "claude-opus-4-1"

[model_providers.custom]
wire_api = "anthropic"
"#,
            "modelCatalog": {
                "models": [
                    { "model": "claude-opus-4-1[1m]" }
                ]
            }
        }));
        let mut body = json!({ "model": "claude-opus-4-1[1m]", "input": "hi" });
        let result = apply_codex_upstream_model(&provider, &mut body);
        assert_eq!(result.as_deref(), Some("claude-opus-4-1[1m]"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("claude-opus-4-1[1m]")
        );
    }

    #[test]
    fn test_anthropic_auth_defaults_to_bearer() {
        // No meta.apiKeyField (defaults to ANTHROPIC_AUTH_TOKEN) → Authorization: Bearer only
        let adapter = CodexAdapter::new();
        let provider = create_provider(json!({
            "apiFormat": "anthropic",
            "auth": { "OPENAI_API_KEY": "sk-anthropic-key-123" }
        }));

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.strategy, AuthStrategy::Bearer);

        let headers = adapter.get_auth_headers(&auth).unwrap();
        let names: Vec<String> = headers
            .iter()
            .map(|(name, _)| name.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["authorization".to_string()]);
    }

    #[test]
    fn test_anthropic_auth_x_api_key_when_selected() {
        // meta.apiKeyField = ANTHROPIC_API_KEY → x-api-key only
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "apiFormat": "anthropic",
            "auth": { "OPENAI_API_KEY": "sk-anthropic-key-123" }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("anthropic".to_string()),
            api_key_field: Some("ANTHROPIC_API_KEY".to_string()),
            ..Default::default()
        });

        let auth = adapter.extract_auth(&provider).unwrap();
        assert_eq!(auth.strategy, AuthStrategy::Anthropic);

        let headers = adapter.get_auth_headers(&auth).unwrap();
        let names: Vec<String> = headers
            .iter()
            .map(|(name, _)| name.as_str().to_string())
            .collect();
        assert_eq!(names, vec!["x-api-key".to_string()]);
    }

    #[test]
    fn test_build_url_origin_adds_v1() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://api.openai.com", "/responses");
        assert_eq!(url, "https://api.openai.com/v1/responses");
    }

    #[test]
    fn test_build_url_custom_prefix_no_v1() {
        let adapter = CodexAdapter::new();
        let url = adapter.build_url("https://example.com/openai", "/responses");
        assert_eq!(url, "https://example.com/openai/responses");
    }

    #[test]
    fn test_build_url_dedup_v1() {
        let adapter = CodexAdapter::new();
        // base_url 已包含 /v1，endpoint 也包含 /v1
        let url = adapter.build_url("https://www.packyapi.com/v1", "/v1/responses");
        assert_eq!(url, "https://www.packyapi.com/v1/responses");
    }

    #[test]
    fn test_build_url_chatgpt_codex_backend_strips_openai_v1_prefix() {
        let adapter = CodexAdapter::new();

        let url = adapter.build_url("https://chatgpt.com/backend-api/codex", "/v1/responses");
        assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");

        let compact_url = adapter.build_url(
            "https://chatgpt.com/backend-api/codex",
            "/v1/responses/compact?conversation=1",
        );
        assert_eq!(
            compact_url,
            "https://chatgpt.com/backend-api/codex/responses/compact?conversation=1"
        );
    }

    #[test]
    fn multirouter_native_official_route_uses_codex_current_login_for_compact() {
        let router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.6"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "native_codex_auth" }
                        }
                    }]
                }
            }),
            None,
        );
        let route = &router.settings_config["codexRouting"]["routes"][0];
        let routed = build_codex_route_probe_provider(&router, route, None);
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());

        let effective = materialize_codex_routed_provider_from_target(&routed, &official);
        assert!(is_codex_official_provider(&effective));
        assert_eq!(
            effective
                .settings_config
                .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert_ne!(
            effective
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            explain_codex_responses_upstream_protocol(&effective).protocol,
            CodexResponsesUpstreamProtocol::Responses
        );
        let adapter = CodexAdapter::new();
        assert_eq!(
            adapter.build_url(
                &adapter
                    .extract_base_url(&effective)
                    .expect("official base URL"),
                "/v1/responses/compact?conversation=1",
            ),
            "https://chatgpt.com/backend-api/codex/responses/compact?conversation=1"
        );
        assert!(
            adapter.extract_auth(&effective).is_none(),
            "native route must not ask the CCSM OAuth manager for credentials"
        );
    }

    #[test]
    fn multirouter_account_pool_route_is_explicit_and_has_no_fixed_auth() {
        let router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "officialAuth": { "mode": "account_pool" },
                    "routes": [{
                        "id": "official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.6"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "account_pool" }
                        }
                    }]
                }
            }),
            None,
        );
        let route = &router.settings_config["codexRouting"]["routes"][0];
        let routed = build_codex_route_probe_provider(&router, route, None);
        assert_eq!(
            routed.settings_config[CODEX_ACCOUNT_POOL_ENABLED],
            JsonValue::Bool(true)
        );
        assert_ne!(
            routed
                .settings_config
                .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
                .and_then(JsonValue::as_bool),
            Some(true)
        );

        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());
        let effective = materialize_codex_routed_provider_from_target(&routed, &official);

        assert!(is_codex_official_provider(&effective));
        assert_eq!(
            effective.settings_config[CODEX_ACCOUNT_POOL_ENABLED],
            JsonValue::Bool(true)
        );
        assert!(effective.settings_config.get("auth").is_none());
        assert!(effective
            .meta
            .as_ref()
            .and_then(|meta| meta.auth_binding.as_ref())
            .is_none());
        assert_eq!(
            explain_codex_responses_upstream_protocol(&effective).protocol,
            CodexResponsesUpstreamProtocol::Responses
        );
    }

    #[test]
    fn legacy_routed_official_provider_reads_provider_owned_auth() {
        let router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.6"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "provider_config" }
                        }
                    }]
                }
            }),
            None,
        );
        let route = &router.settings_config["codexRouting"]["routes"][0];
        let routed = build_codex_route_probe_provider(&router, route, None);
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {}, "config": "" }),
            None,
        );
        official.category = Some("official".to_string());
        official.meta = Some(ProviderMeta {
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::ManagedOauth,
                account_id: Some("account-legacy".to_string()),
            }),
            ..Default::default()
        });

        let effective = materialize_codex_routed_provider_from_target(&routed, &official);

        assert_eq!(
            effective
                .meta
                .as_ref()
                .and_then(|meta| meta.auth_binding.as_ref())
                .and_then(|binding| binding.account_id.as_deref()),
            Some("account-legacy")
        );
        assert_eq!(
            effective
                .settings_config
                .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
                .and_then(JsonValue::as_bool),
            None
        );
    }

    // 官方客户端检测测试
    #[test]
    fn test_is_official_client_vscode() {
        assert!(CodexAdapter::is_official_client("codex_vscode/1.0.0"));
        assert!(CodexAdapter::is_official_client("codex_vscode/2.3.4"));
        assert!(CodexAdapter::is_official_client("codex_vscode/0.1"));
    }

    #[test]
    fn test_is_official_client_cli() {
        assert!(CodexAdapter::is_official_client("codex_cli_rs/1.0.0"));
        assert!(CodexAdapter::is_official_client("codex_cli_rs/0.5.2"));
    }

    #[test]
    fn test_is_not_official_client() {
        assert!(!CodexAdapter::is_official_client("Mozilla/5.0"));
        assert!(!CodexAdapter::is_official_client("curl/7.68.0"));
        assert!(!CodexAdapter::is_official_client("python-requests/2.25.1"));
        assert!(!CodexAdapter::is_official_client("codex_other/1.0.0"));
        assert!(!CodexAdapter::is_official_client(""));
    }

    #[test]
    fn test_is_official_client_partial_match() {
        // 必须从开头匹配
        assert!(!CodexAdapter::is_official_client("some codex_vscode/1.0.0"));
        assert!(!CodexAdapter::is_official_client(
            "prefix_codex_cli_rs/1.0.0"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_active_wire_api() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "chat_only"
model = "gpt-5"

[model_providers.chat_only]
name = "Chat Only"
base_url = "https://example.com/v1"
wire_api = "chat"
"#
        }));

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/responses?stream=true"
        ));
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/chat/completions"
        ));
    }

    #[test]
    fn test_managed_codex_oauth_stays_on_native_responses() {
        let mut provider = create_provider(json!({
            "auth": {
                "auth_mode": "chatgpt"
            }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".to_string()),
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        let decision = explain_codex_responses_upstream_protocol(&provider);

        assert_eq!(decision.protocol, CodexResponsesUpstreamProtocol::Responses);
        assert_eq!(decision.source, "managed_codex_oauth");
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
        assert!(!should_convert_codex_responses_to_messages(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_for_legacy_deepseek_responses_wire_api() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "responses"
"#
        }));

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_provider_keeps_openai_responses_wire_api() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "openai"
model = "gpt-5.4-mini"

[model_providers.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
wire_api = "responses"
"#
        }));

        assert!(!codex_provider_uses_chat_completions(&provider));
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_full_chat_url() {
        let provider = create_provider(json!({
            "base_url": "https://example.com/v1/chat/completions"
        }));

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses/compact"
        ));
    }

    /// 验证 sense nova ShangTang 上游被识别为 Chat Completions-only。
    ///
    /// ShangTang 的 token.sensenova.cn 只有 Chat Completions 端点，
    /// 没有可用的 Responses 实现。如果协议检测返回 Responses（native），
    /// Codex 的 Response API 请求会直接发给 Chat-only 端点，导致
    /// HTTP 400 invalid_tool_call_id（Issue #12 / upstream #4973）。
    /// 检查 should_convert_codex_responses_to_chat 必须返回 true。
    #[test]
    fn test_codex_provider_uses_chat_completions_for_sensenova_url() {
        let provider = create_provider(json!({
            "base_url": "https://token.sensenova.cn/v1"
        }));

        assert!(
            codex_provider_uses_chat_completions(&provider),
            "ShangTang SenseNova (sensenova.cn) must be detected as Chat Completions-only"
        );
        assert!(
            should_convert_codex_responses_to_chat(&provider, "/v1/responses"),
            "Responses for ShangTang must be converted to Chat only"
        );
    }

    #[test]
    fn test_codex_provider_converts_remote_compact_for_chat_route() {
        let mut provider = create_provider(json!({
            "base_url": "https://example.com/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        assert!(codex_provider_uses_chat_completions(&provider));
        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/responses/compact?stream=true"
        ));
        assert!(!should_convert_codex_responses_to_messages(
            &provider,
            "/responses/compact?stream=true"
        ));
    }

    #[test]
    fn codex_route_supports_responses_compaction_uses_route_capability_and_official_id() {
        let third_party = create_provider(json!({
            "codexResolvedRouteId": "router-deepseek",
            "codexResolvedCapabilities": {}
        }));
        assert!(!codex_route_supports_responses_compaction(&third_party));

        let opted_in = create_provider(json!({
            "codexResolvedRouteId": "router-deepseek",
            "codexResolvedCapabilities": {
                "supportsRemoteCompaction": true
            }
        }));
        assert!(codex_route_supports_responses_compaction(&opted_in));

        let official_route = create_provider(json!({
            "codexResolvedRouteId": "router-codex-official",
            "codexResolvedCapabilities": {}
        }));
        assert!(codex_route_supports_responses_compaction(&official_route));
    }

    #[test]
    fn codex_provider_remote_compaction_enabled_defaults_false_for_third_party() {
        let provider = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
name = "DeepSeek"
"#
        }));

        assert!(!codex_provider_remote_compaction_enabled(&provider));
    }

    #[test]
    fn codex_provider_remote_compaction_enabled_honors_toml_and_structured_opt_in() {
        let toml_enabled = create_provider(json!({
            "config": r#"model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
"#
        }));
        assert!(codex_provider_remote_compaction_enabled(&toml_enabled));

        let structured_enabled = create_provider(json!({
            "codexRemoteCompaction": true
        }));
        assert!(codex_provider_remote_compaction_enabled(
            &structured_enabled
        ));
    }

    #[test]
    fn codex_provider_remote_compaction_enabled_tracks_route_backend() {
        let official_only = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "official",
                    "upstream": {
                        "auth": { "source": "managed_codex_oauth" }
                    }
                }]
            }
        }));
        assert!(codex_provider_remote_compaction_enabled(&official_only));

        let third_party_only = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "deepseek",
                    "upstream": {
                        "auth": { "source": "provider_config" }
                    }
                }]
            }
        }));
        assert!(!codex_provider_remote_compaction_enabled(&third_party_only));

        let mixed = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "official",
                        "upstream": {
                            "auth": { "source": "managed_codex_oauth" }
                        }
                    },
                    {
                        "id": "deepseek",
                        "upstream": {
                            "auth": { "source": "provider_config" }
                        }
                    }
                ]
            }
        }));
        assert!(!codex_provider_remote_compaction_enabled(&mixed));
    }

    #[test]
    fn test_codex_provider_uses_chat_completions_from_meta_api_format_for_responses() {
        let mut provider = create_provider(json!({
            "base_url": "https://api.deepseek.com/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        assert!(should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_codex_provider_uses_messages_from_explicit_api_format() {
        let provider = create_provider(json!({
            "apiFormat": "openai_messages",
            "base_url": "https://api.anthropic-gateway.local/v1"
        }));

        let decision = explain_codex_responses_upstream_protocol(&provider);

        assert_eq!(decision.protocol, CodexResponsesUpstreamProtocol::Messages);
        assert_eq!(decision.source, "settings_api_format");
        assert!(should_convert_codex_responses_to_messages(
            &provider,
            "/v1/responses"
        ));
        assert!(!should_convert_codex_responses_to_chat(
            &provider,
            "/v1/responses"
        ));
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_uses_provider_config_model() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "placeholder-client-model",
            "input": "ping"
        });

        let upstream_model = apply_codex_chat_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_preserves_catalog_model_selection() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#,
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash" },
                    { "model": "kimi-k2" }
                ]
            }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "kimi-k2",
            "input": "ping"
        });

        let upstream_model = apply_codex_chat_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("kimi-k2"));
        assert_eq!(body.get("model").and_then(|v| v.as_str()), Some("kimi-k2"));
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_uses_catalog_upstream_model() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "thirdparty"
model = "gpt-5.5-thirdparty"

[model_providers.thirdparty]
name = "Third-party GPT"
base_url = "https://api.thirdparty.example/v1"
wire_api = "responses"
"#,
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.5-thirdparty",
                        "upstreamModel": "gpt-5.5"
                    }
                ]
            }
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "gpt-5.5-thirdparty",
            "input": "ping"
        });

        let upstream_model = apply_codex_chat_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("gpt-5.5"));
        assert_eq!(body.get("model").and_then(|v| v.as_str()), Some("gpt-5.5"));
    }

    #[test]
    fn test_apply_codex_request_upstream_model_uses_catalog_for_native_responses() {
        let provider = create_provider(json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.5-thirdparty",
                        "upstream_model": "gpt-5.5"
                    }
                ]
            }
        }));
        let mut body = json!({
            "model": "gpt-5.5-thirdparty",
            "input": "ping"
        });

        let upstream_model = apply_codex_request_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("gpt-5.5"));
        assert_eq!(body.get("model").and_then(|v| v.as_str()), Some("gpt-5.5"));
    }

    #[test]
    fn test_apply_codex_request_upstream_model_route_override_takes_priority() {
        let mut settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.5-thirdparty",
                        "upstreamModel": "gpt-5.5"
                    }
                ]
            }
        });
        settings.as_object_mut().unwrap().insert(
            CODEX_RESOLVED_UPSTREAM_MODEL_OVERRIDE.to_string(),
            json!("route-overridden-model"),
        );
        let provider = create_provider(settings);
        let mut body = json!({
            "model": "gpt-5.5-thirdparty",
            "input": "ping"
        });

        let upstream_model = apply_codex_request_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("route-overridden-model"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("route-overridden-model")
        );
    }

    #[test]
    fn test_apply_codex_chat_upstream_model_forces_unmatched_fallback_route_model() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#,
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5" },
                    { "model": "deepseek-v4-flash" }
                ]
            },
            "codexResolvedRouteMatched": false
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "gpt-5.5",
            "input": "ping"
        });

        let upstream_model = apply_codex_chat_upstream_model(&provider, &mut body);

        assert_eq!(upstream_model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(
            body.get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-flash")
        );
    }

    #[test]
    fn catalog_aliases_map_to_the_same_wire_model_for_native_and_converted_requests() {
        for (alias_field, alias_value) in [
            ("aliases", json!(["Alias-For-Model"])),
            ("aliases", json!({"Alias-For-Model": "public-model"})),
            ("alias", json!(["Alias-For-Model"])),
            ("canonicalSlug", json!("Alias-For-Model")),
            ("canonical_slug", json!("Alias-For-Model")),
        ] {
            let mut row = json!({
                "model": "public-model",
                "upstreamModel": "wire-model-a"
            });
            row[alias_field] = alias_value;
            let provider = create_provider(json!({
                "model": "default-model-b",
                "modelCatalog": {"models": [row]}
            }));
            let request = json!({"model": "  ALIAS-for-model  ", "input": "ping"});
            let mut native = request.clone();
            let mut converted = request;
            assert_eq!(
                prepare_codex_native_responses_model(&provider, &mut native)
                    .expect("native model mapping")
                    .as_deref(),
                Some("wire-model-a"),
                "native {alias_field}"
            );
            assert_eq!(
                apply_codex_upstream_model(&provider, &mut converted).as_deref(),
                Some("wire-model-a"),
                "converted {alias_field}"
            );
            assert_eq!(native["model"], json!("wire-model-a"));
            assert_eq!(converted["model"], json!("wire-model-a"));
        }
    }

    #[test]
    fn blocked_catalog_aliases_never_revive_default_route_or_inferred_reasoning() {
        for models in [
            json!([
                {"model": "first", "aliases": ["deepseek-blocked"]},
                {"model": "second", "aliases": ["deepseek-blocked"]}
            ]),
            json!([{
                "model": "disabled", "aliases": ["deepseek-blocked"], "enabled": false
            }]),
        ] {
            for unmatched in [false, true] {
                let mut provider = create_provider(json!({
                    "baseUrl": "https://openrouter.ai/api/v1",
                    "model": "default-model",
                    "modelCatalog": {"models": models},
                    "codexResolvedRouteMatched": !unmatched,
                    "codexResolvedUpstreamModelOverride": "route-override"
                }));
                provider.meta = Some(ProviderMeta {
                    codex_chat_reasoning: Some(CodexChatReasoningConfig {
                        supports_effort: Some(true),
                        effort_param: Some("reasoning_effort".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                let original = json!({"model": "deepseek-blocked", "input": "ping"});
                let mut native = original.clone();
                let mut converted = original.clone();
                let mut direct = original.clone();
                assert!(apply_codex_request_upstream_model(&provider, &mut direct).is_none());
                let native_error = prepare_codex_native_responses_model(&provider, &mut native)
                    .expect_err("native request admission must reject blocked catalog identities");
                assert!(native_error.to_string().contains("catalog"));
                assert!(apply_codex_upstream_model(&provider, &mut converted).is_none());
                assert_eq!(native, original);
                assert_eq!(converted, original);
                assert_eq!(direct, original);
                assert!(resolve_codex_chat_reasoning_config(&provider, &original).is_none());
                assert!(infer_codex_chat_reasoning_config(&provider, &original).is_none());
            }
        }
    }

    #[test]
    fn catalog_admission_rejects_disabled_or_ambiguous_model_before_protocol_validation() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "modelCatalog": {"models": [
                {"model": "excluded", "aliases": ["excluded-alias"], "upstreamModel": "wire", "enabled": false},
                {"model": "first", "aliases": ["shared-alias"], "upstreamModel": "wire"},
                {"model": "second", "aliases": ["shared-alias"], "upstreamModel": "wire"},
                {"model": "active", "upstreamModel": "wire"}
            ]}
        }));
        let mut accepted = Vec::new();
        for public_model in ["excluded", "excluded-alias", "shared-alias"] {
            if validate_codex_provider_api_capability(&provider, public_model, "wire", &db, 0)
                .is_ok()
            {
                accepted.push(public_model.to_string());
            }
        }
        provider.settings_config["codexResolvedCanonicalModel"] = json!("excluded");
        if validate_codex_provider_api_capability(&provider, "active", "wire", &db, 0).is_ok() {
            accepted.push("excluded canonical identity behind active public model".to_string());
        }
        assert!(
            accepted.is_empty(),
            "catalog admission must reject excluded or ambiguous identities before API protocol checks; accepted: {}",
            accepted.join(", ")
        );
    }

    #[test]
    fn catalog_admission_preserves_unknown_models_and_does_not_recheck_wire_as_public_id() {
        let db = Database::memory().expect("memory database");
        for settings in [
            json!({}),
            json!({"modelCatalog": {"models": "malformed"}}),
            json!({"modelCatalog": {"models": []}}),
            json!({"modelCatalog": {"models": [{"model": "other", "enabled": false}]}}),
        ] {
            let provider = create_provider(settings);
            validate_codex_provider_api_capability(&provider, "unknown", "wire", &db, 0)
                .expect("missing catalog identity is not an explicit exclusion");
        }
        let provider = create_provider(json!({
            "modelCatalog": {"models": [
                {"model": "active", "upstreamModel": "excluded"},
                {"model": "excluded", "upstreamModel": "other-wire", "enabled": false}
            ]}
        }));
        validate_codex_provider_api_capability(&provider, "active", "excluded", &db, 0).expect(
            "an active row owns its wire identity even when it matches a disabled public row",
        );
    }

    #[test]
    fn fallback_reasoning_uses_wire_model_instead_of_public_alias() {
        let provider = create_provider(json!({
            "baseUrl": "https://gateway.example/v1",
            "modelCatalog": {"models": [{
                "model": "public-model", "aliases": ["deepseek-marketing-alias"],
                "upstreamModel": "opaque-wire-model"
            }]}
        }));
        assert!(infer_codex_chat_reasoning_config(
            &provider,
            &json!({"model": "deepseek-marketing-alias"})
        )
        .is_none());

        let provider = create_provider(json!({
            "baseUrl": "http://vllm.local/v1",
            "modelCatalog": {"models": [{
                "model": "deepseek-marketing-alias", "upstreamModel": "Qwen/custom-future-model"
            }]}
        }));
        let config = infer_codex_chat_reasoning_config(
            &provider,
            &json!({"model": "deepseek-marketing-alias"}),
        )
        .expect("wire Qwen model retains vLLM safety defaults");
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.min_output_tokens, Some(QWEN_VLLM_MIN_OUTPUT_TOKENS));
    }

    #[test]
    fn fallback_reasoning_isolates_platforms_from_wrapper_and_foreign_vendor_names() {
        for (id, base_url, expected_parameter) in [
            (
                "openrouter",
                "https://openrouter.ai/api/v1",
                Some("reasoning.effort"),
            ),
            ("sublyx", "https://sublyx.org/v1", None),
            ("vllm", "http://vllm.local/v1", Some("none")),
            (
                "zhipu",
                "https://api.z.ai/api/paas/v4",
                Some("reasoning_effort"),
            ),
            (
                "dashscope",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Some("none"),
            ),
            ("siliconflow", "https://api.siliconflow.cn/v1", Some("none")),
        ] {
            let mut provider = create_provider(json!({
                "baseUrl": base_url,
                "codexResolvedTargetProviderId": format!("target-{id}"),
                "codexResolvedTargetProviderName": "Original target",
                "modelCatalog": {"models": [{
                    "model": "public-model", "upstreamModel": "deepseek-qwen-future-model"
                }]}
            }));
            // Wrapper labels are user-facing only, never transport evidence.
            provider.name = if id == "openrouter" {
                "Sublyx route"
            } else {
                "OpenRouter route"
            }
            .into();
            let config =
                infer_codex_chat_reasoning_config(&provider, &json!({"model": "public-model"}));
            assert_eq!(
                config
                    .as_ref()
                    .and_then(|config| config.effort_param.as_deref()),
                expected_parameter,
                "platform {id}"
            );
            if id == "vllm" {
                assert_eq!(
                    config.unwrap().min_output_tokens,
                    Some(QWEN_VLLM_MIN_OUTPUT_TOKENS)
                );
            }
        }
    }

    #[test]
    fn explicit_unknown_or_unsupported_reasoning_is_not_replaced_by_platform_fallback() {
        for state in ["unknown", "confirmed_unsupported"] {
            let provider = create_provider(json!({
                "baseUrl": "https://openrouter.ai/api/v1",
                "modelCatalog": {"models": [{
                    "model": "deepseek-custom", "reasoning": {
                        "schemaVersion": 2, "supportStatus": state,
                        "controlKind": if state == "unknown" {"unknown"} else {"none"},
                        "supportedEfforts": [], "defaultEffort": null, "disableAllowed": false,
                        "source": "user", "upstream": {"format": "none", "parameter": "none", "effortMap": {}}
                    }
                }]}
            }));
            let config = resolve_codex_chat_reasoning_config(
                &provider,
                &json!({"model": "deepseek-custom"}),
            )
            .expect("explicit declaration remains authoritative");
            assert_eq!(config.supports_effort, Some(false), "{state}");
            assert_eq!(config.effort_param.as_deref(), Some("none"), "{state}");
        }
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_infers_deepseek_effort_support() {
        // 使用非内置清单模型（deepseek-chat），验证平台/模型推断分支。
        // deepseek-v4-pro/flash 在内置清单中，会走能力派生路径（见
        // test_resolve_codex_chat_reasoning_builtin_deepseek_v4_pro）。
        let provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-chat"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "chat"
"#
        }));

        let config =
            resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "deepseek-chat" }))
                .unwrap();

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(true));
        assert_eq!(config.effort_value_mode.as_deref(), Some("deepseek"));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_builtin_deepseek_v4_pro() {
        // deepseek-v4-pro 在内置清单中：无用户声明/meta 时，请求配置由内置能力派生，
        // effort_value_mode 为 capability 形态（精确档位 + 映射），而非通用 deepseek 模式。
        let provider = create_provider(json!({
            "config": r#"
model_provider = "deepseek"
model = "deepseek-v4-pro"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "chat"
"#
        }));

        let config =
            resolve_codex_chat_reasoning_config(&provider, &json!({ "model": "deepseek-v4-pro" }))
                .unwrap();

        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.supports_effort, Some(true));
        assert_eq!(config.effort_param.as_deref(), Some("reasoning_effort"));
        assert!(
            config
                .effort_value_mode
                .as_deref()
                .is_some_and(|mode| mode.starts_with("capability|") && mode.contains("max=max")),
            "builtin deepseek-v4-pro should use capability effort mode, got {:?}",
            config.effort_value_mode
        );
        // 内置声明 disableAllowed=true → 关闭契约成立。
        assert!(config.disable_contract);
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_prefers_glm_5_2_library_over_inference() {
        use crate::proxy::providers::transform_codex_chat::map_codex_reasoning_effort;

        let provider = create_provider(json!({
            "config": r#"
model_provider = "zhipu_glm"
model = "glm-5.2"

[model_providers.zhipu_glm]
name = "Zhipu GLM"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
wire_api = "chat"
"#
        }));
        let body = json!({ "model": "glm-5.2" });
        // Keep the original heuristic fallback covered, but the selected
        // official platform's maintained declaration must outrank it.
        let inferred = infer_codex_chat_reasoning_config(&provider, &body).unwrap();
        assert_eq!(inferred.effort_value_mode.as_deref(), Some("deepseek"));
        let resolved = crate::reasoning_capabilities::resolve_codex_model_capability(
            &provider, "glm-5.2", None,
        );
        assert_eq!(
            resolved.source,
            crate::reasoning_capabilities::CapabilitySource::Library
        );
        let capability = resolved.capability.expect("maintained Zhipu capability");
        assert_eq!(capability.supported_efforts, vec!["none", "high", "max"]);
        assert_eq!(capability.default_effort.as_deref(), Some("max"));
        assert!(capability.disable_allowed);
        assert_eq!(capability.upstream.format, "string");
        assert_eq!(capability.upstream.parameter, "reasoning_effort");

        let config = resolve_codex_chat_reasoning_config(&provider, &body).unwrap();
        assert_eq!(config.supports_thinking, Some(true));
        assert_eq!(config.thinking_param.as_deref(), Some("thinking"));
        assert_eq!(config.supports_effort, Some(true));
        assert_eq!(config.effort_param.as_deref(), Some("reasoning_effort"));
        assert_eq!(config.output_format.as_deref(), Some("reasoning_content"));
        assert!(config.disable_contract);
        assert_eq!(
            config.effort_value_mode.as_deref(),
            Some("capability|high,max|none=none,minimal=none,low=high,medium=high,high=high,xhigh=max,max=max,ultra=max")
        );
        for (effort, expected) in [
            ("none", "none"),
            ("minimal", "none"),
            ("low", "high"),
            ("medium", "high"),
            ("high", "high"),
            ("xhigh", "max"),
            ("max", "max"),
            ("ultra", "max"),
        ] {
            assert_eq!(
                map_codex_reasoning_effort(effort, &config).expect("maintained GLM effort mapping"),
                Some(expected),
                "{effort}"
            );
        }
        assert!(map_codex_reasoning_effort("unknown-effort", &config).is_err());
    }

    #[test]
    fn openrouter_wire_graded_capability_does_not_emit_vendor_thinking() {
        let capability: super::super::codex_reasoning::CodexModelReasoningCapability =
            serde_json::from_value(json!({
                "schemaVersion": 2, "supportStatus": "confirmed_supported",
                "controlKind": "graded", "supportedEfforts": ["none", "low", "high"],
                "disableAllowed": true,
                "upstream": {
                    "format": "reasoning_object", "parameter": "reasoning.effort",
                    "effortMap": {"none": "none", "low": "low", "high": "high"}
                }
            }))
            .unwrap();
        assert!(capability.validate().is_ok());
        let config = codex_chat_reasoning_config_from_capability(capability);
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        for effort in ["low", "high", "none"] {
            let result = super::super::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                json!({"model": "gateway/graded", "input": "hello", "reasoning": {"effort": effort}}),
                Some(&config),
            ).unwrap();
            assert_eq!(result["reasoning"], json!({"effort": effort}));
            assert!(result.get("thinking").is_none());
            assert!(result.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn openrouter_wire_no_control_capability_does_not_invent_a_thinking_switch() {
        for kind in ["none", "unknown"] {
            let capability: super::super::codex_reasoning::CodexModelReasoningCapability =
                serde_json::from_value(json!({
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": kind, "supportedEfforts": [], "disableAllowed": true,
                    "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort"}
                }))
                .unwrap();
            assert!(capability.validate().is_ok());
            let config = codex_chat_reasoning_config_from_capability(capability);
            assert_eq!(config.thinking_param.as_deref(), Some("none"), "{kind}");
            for effort in ["high", "none"] {
                let result = super::super::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                    json!({"model": "openrouter/free", "input": "hello", "reasoning": {"effort": effort}}),
                    Some(&config),
                ).unwrap();
                assert!(
                    result.get("reasoning").is_none(),
                    "{kind}: no declared wire control"
                );
                assert!(result.get("thinking").is_none(), "{kind}");
                assert!(result.get("reasoning_effort").is_none(), "{kind}");
            }
        }
    }

    #[test]
    fn openrouter_wire_all_twenty_included_models_match_actual_request_contracts() {
        use crate::proxy::providers::codex_reasoning::ReasoningControlKind;
        use crate::reasoning_capabilities::provider_metadata::openrouter_reasoning_capability_from_model_entry;
        let fixture: JsonValue = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tests/fixtures/codexIncludedModelReasoning.json"
        )))
        .unwrap();
        let provider = fixture["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["key"] == "openrouter")
            .unwrap();
        let models = provider["models"].as_array().unwrap();
        assert_eq!(
            models.len(),
            20,
            "keep coverage exhaustive for the audited included set"
        );
        let mut tested = std::collections::HashSet::new();
        for model in models {
            let id = model["apiModel"]["id"].as_str().unwrap();
            assert!(tested.insert(id));
            let capability = openrouter_reasoning_capability_from_model_entry(&model["apiModel"])
                .unwrap_or_else(|| panic!("{id}: public API declaration must parse"));
            assert!(capability.validate().is_ok(), "{id}");
            let kind = capability.effective_control_kind();
            let disable_allowed = capability.disable_allowed;
            let config = codex_chat_reasoning_config_from_capability(capability);
            let mut requested_efforts = vec!["high".to_string()];
            requested_efforts.extend(
                model["expected"]["pickerEfforts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|effort| effort.as_str().unwrap().to_string()),
            );
            if disable_allowed {
                requested_efforts.push("none".to_string());
            }
            requested_efforts.sort();
            requested_efforts.dedup();
            for effort in requested_efforts {
                let result = super::super::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                    json!({"model": id, "input": "hello", "reasoning": {"effort": effort}}),
                    Some(&config),
                ).unwrap_or_else(|error| panic!("{id}: {effort}: {error}"));
                for forbidden in [
                    "thinking",
                    "enable_thinking",
                    "reasoning_effort",
                    "reasoning.enabled",
                    "reasoning.max_tokens",
                ] {
                    assert!(
                        result.get(forbidden).is_none(),
                        "{id}: {effort}: forbidden field {forbidden}"
                    );
                }
                assert!(
                    result.pointer("/reasoning/max_tokens").is_none(),
                    "{id}: no invented budgets"
                );
                match kind {
                    ReasoningControlKind::Graded => {
                        let expected =
                            super::super::transform_codex_chat::map_codex_reasoning_effort(
                                &effort, &config,
                            )
                            .unwrap()
                            .expect("graded mapping");
                        assert_eq!(
                            result["reasoning"],
                            json!({"effort": expected}),
                            "{id}: {effort}"
                        );
                    }
                    ReasoningControlKind::Boolean | ReasoningControlKind::Budget => {
                        assert_eq!(
                            result["reasoning"],
                            json!({"enabled": effort != "none"}),
                            "{id}: {effort}"
                        );
                    }
                    ReasoningControlKind::None | ReasoningControlKind::Unknown => {
                        assert!(
                            result.get("reasoning").is_none(),
                            "{id}: no invented controls"
                        );
                    }
                }
            }
            let result =
                super::super::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                    json!({"model": id, "input": "hello"}),
                    Some(&config),
                )
                .unwrap();
            assert!(
                result.get("reasoning").is_none(),
                "{id}: retain unrequested upstream defaults"
            );
            assert!(
                result.get("thinking").is_none(),
                "{id}: no unrequested vendor field"
            );
            assert!(
                result.get("max_tokens").is_none(),
                "{id}: no invented output cap"
            );
            assert!(
                result.get("max_completion_tokens").is_none(),
                "{id}: no invented output cap"
            );
        }
    }

    #[test]
    fn openrouter_wire_budget_does_not_invent_budget_or_generic_thinking_controls() {
        for disable_allowed in [false, true] {
            let capability: super::super::codex_reasoning::CodexModelReasoningCapability =
                serde_json::from_value(json!({
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": "budget", "supportedEfforts": [],
                    "disableAllowed": disable_allowed,
                    "upstream": {"format": "budget", "parameter": "reasoning.max_tokens"}
                }))
                .unwrap();
            assert!(capability.validate().is_ok());
            let config = codex_chat_reasoning_config_from_capability(capability);
            assert_eq!(config.thinking_param.as_deref(), Some("reasoning.enabled"));
            assert_eq!(config.supports_effort, Some(false));
            assert_eq!(config.effort_param.as_deref(), Some("none"));
            assert_eq!(config.disable_contract, disable_allowed);
            for effort in ["high", "none"] {
                let input = json!({
                    "model": "nvidia/nemotron-budget", "input": "hello",
                    "reasoning": {"effort": effort}
                });
                let result = super::super::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                    input, Some(&config),
                ).unwrap();
                if effort == "none" && !disable_allowed {
                    assert!(result.get("reasoning").is_none());
                } else {
                    assert_eq!(result["reasoning"], json!({"enabled": effort != "none"}));
                }
                assert!(result.pointer("/reasoning/max_tokens").is_none());
                assert!(result.pointer("/reasoning/effort").is_none());
                assert!(result.get("reasoning_effort").is_none());
                assert!(result.get("thinking").is_none());
            }
        }
    }

    #[test]
    fn openrouter_wire_changes_do_not_relabel_other_provider_controls() {
        for (format, parameter, expected_thinking, expected_effort) in [
            ("boolean", "enable_thinking", "enable_thinking", "none"),
            ("boolean", "thinking", "thinking", "none"),
            ("budget", "thinking_budget", "thinking", "none"),
            ("string", "reasoning_effort", "thinking", "reasoning_effort"),
        ] {
            let graded = format == "string";
            let capability: super::super::codex_reasoning::CodexModelReasoningCapability =
                serde_json::from_value(json!({
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": if graded {"graded"} else if format == "budget" {"budget"} else {"boolean"},
                    "supportedEfforts": if graded {json!(["high"])} else {json!([])},
                    "disableAllowed": true,
                    "upstream": {"format": format, "parameter": parameter, "effortMap": if graded {json!({"high": "high"})} else {json!({})}}
                })).unwrap();
            assert!(capability.validate().is_ok());
            let config = codex_chat_reasoning_config_from_capability(capability);
            assert_eq!(
                config.thinking_param.as_deref(),
                Some(expected_thinking),
                "{parameter}"
            );
            assert_eq!(
                config.effort_param.as_deref(),
                Some(expected_effort),
                "{parameter}"
            );
            assert_eq!(config.supports_effort, Some(graded), "{parameter}");
        }
    }

    #[test]
    fn declared_glm_capability_drives_request_mapping_config() {
        let provider = create_provider(json!({
            "modelCatalog": {"models": [{
                "model": "glm-5.2",
                "reasoning": {
                    "supported": true,
                    "supportedEfforts": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
                    "defaultEffort": "max",
                    "disableAllowed": true,
                    "upstream": {
                        "format": "string", "parameter": "reasoning_effort",
                        "effortMap": {"none":"none","minimal":"none","low":"high","medium":"high","high":"high","xhigh":"max","max":"max"}
                    },
                    "outputFormat": "reasoning_content"
                }
            }]}
        }));
        let config = resolve_codex_chat_reasoning_config(&provider, &json!({"model":"glm-5.2"}))
            .expect("reasoning config");
        assert_eq!(config.effort_param.as_deref(), Some("reasoning_effort"));
        assert!(config
            .effort_value_mode
            .as_deref()
            .is_some_and(|mode| mode.contains("medium=high") && mode.contains("xhigh=max")));
    }

    #[test]
    fn native_responses_maps_codex_ultra_to_declared_provider_effort() {
        let provider = create_provider(json!({
            "modelCatalog": {"models": [{
                "model": "qwen3.8",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "xhigh"],
                    "defaultEffort": "medium",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {
                            "low": "low",
                            "medium": "medium",
                            "high": "xhigh",
                            "xhigh": "xhigh",
                            "max": "xhigh"
                        }
                    },
                    "codexUltraOrchestration": {"enabled": true},
                    "outputFormat": "reasoning_text"
                }
            }]}
        }));
        let mut body = json!({
            "model": "qwen3.8",
            "input": "hello",
            "reasoning": {"effort": "max"}
        });

        apply_codex_native_responses_reasoning_effort(&provider, &mut body)
            .expect("declared effort map should apply");

        assert_eq!(body["reasoning"]["effort"], "xhigh");
    }

    #[test]
    fn qwen_shaped_capability_clamps_high_effort_to_nearest_supported() {
        // 回归锁定（现场 422）：Qwen Provider 声明 low/medium/xhigh + Ultra→xhigh，
        // 但 Codex 主模型 gpt-5.6-sol 会话可发送声明档 `high`。能力解析必须把
        // high 钳到最近受支持档 xhigh，而不是在请求转换层 fail-closed。
        let provider = create_provider(json!({
            "modelCatalog": {"models": [{
                "model": "qwen3.8",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "xhigh"],
                    "defaultEffort": "medium",
                    "disableAllowed": true,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {"low": "low", "medium": "medium", "xhigh": "xhigh"}
                    },
                    "outputFormat": "reasoning_content"
                },
                "codexUltra": {"enabled": true, "providerEffort": "xhigh"}
            }]}
        }));
        let body = json!({
            "model": "qwen3.8",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });

        let config = resolve_codex_chat_reasoning_config(&provider, &body)
            .expect("Qwen catalog capability should resolve");
        assert!(
            config
                .effort_value_mode
                .as_deref()
                .is_some_and(|mode| mode.contains("high=xhigh")),
            "resolved contract must clamp high to xhigh: {:?}",
            config.effort_value_mode
        );

        let result = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
            body,
            Some(&config),
        )
        .expect("high effort must be clamped, not rejected with 422");
        assert_eq!(result["reasoning_effort"], "xhigh");

        // 阶梯之外的未知档位仍 fail-closed，不得静默猜测。
        let bad_body = json!({
            "model": "qwen3.8",
            "input": "hello",
            "reasoning": {"effort": "ultramax"}
        });
        let bad_config =
            resolve_codex_chat_reasoning_config(&provider, &bad_body).expect("resolve again");
        assert!(
            crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                bad_body,
                Some(&bad_config)
            )
            .is_err()
        );
    }
    #[test]
    fn native_responses_preserves_identity_effort_mapping() {
        let provider = create_provider(json!({
            "modelCatalog": {"models": [{
                "model": "gpt-compatible",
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
                    },
                    "outputFormat": "reasoning_text"
                }
            }]}
        }));
        let mut body = json!({
            "model": "gpt-compatible",
            "input": "hello",
            "reasoning": {"effort": "high"}
        });

        apply_codex_native_responses_reasoning_effort(&provider, &mut body)
            .expect("identity effort map should apply");

        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn optional_reasoning_object_capability_does_not_emit_chat_thinking_control() {
        let provider = create_provider(json!({
            "baseUrl": "https://openrouter.ai/api/v1",
            "modelCatalog": {"models": [{
                "model": "deepseek/deepseek-v4.1-flash-1017",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["max", "high", "low", "none"],
                    "defaultEffort": "high",
                    "disableAllowed": true,
                    "upstream": {
                        "format": "reasoning_object",
                        "parameter": "reasoning.effort",
                        "effortMap": {
                            "none": "none",
                            "low": "low",
                            "high": "high",
                            "max": "max"
                        }
                    },
                    "outputFormat": "reasoning_content"
                }
            }]}
        }));
        let max_request = json!({
            "model": "deepseek/deepseek-v4.1-flash-1017",
            "input": "hello",
            "reasoning": {"effort": "max"}
        });
        let config = resolve_codex_chat_reasoning_config(&provider, &max_request)
            .expect("optional OpenRouter reasoning object capability");
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        let wire = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
            max_request,
            Some(&config),
        )
        .expect("OpenRouter max request conversion");
        assert_eq!(wire["reasoning"], json!({"effort": "max"}));
        assert!(wire.get("thinking").is_none());
        assert!(wire.get("reasoning_effort").is_none());

        let none_request = json!({
            "model": "deepseek/deepseek-v4.1-flash-1017",
            "input": "hello",
            "reasoning": {"effort": "none"}
        });
        let wire = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
            none_request,
            Some(&config),
        )
        .expect("OpenRouter explicit disable conversion");
        assert_eq!(wire["reasoning"], json!({"effort": "none"}));
        assert!(wire.get("thinking").is_none());

        for effort in ["max", "none"] {
            let mut native = json!({
                "model": "deepseek/deepseek-v4.1-flash-1017",
                "input": "hello",
                "reasoning": {"effort": effort}
            });
            prepare_codex_native_responses_model(&provider, &mut native)
                .expect("same capability must apply to native Responses");
            assert_eq!(native["reasoning"], json!({"effort": effort}));
            assert!(native.get("thinking").is_none());
            assert!(native.get("reasoning_effort").is_none());
        }
    }

    #[test]
    fn native_and_chat_reject_unmappable_effort_for_generic_openrouter_fallback() {
        let provider = create_provider(json!({
            "baseUrl": "https://openrouter.ai/api/v1",
            "config": "model_provider = \"openrouter\"\nmodel = \"unknown-model\"\n"
        }));
        for effort in ["ultra", "ultramax"] {
            let mut body = json!({
                "model": "unknown-model",
                "input": "hello",
                "reasoning": {"effort": effort}
            });
            let config = resolve_codex_chat_reasoning_config(&provider, &body)
                .expect("OpenRouter generic reasoning contract");
            let chat_error = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                body.clone(), Some(&config),
            ).expect_err("Chat must not silently drop an unmappable effort");
            let error = apply_codex_native_responses_reasoning_effort(&provider, &mut body)
                .expect_err("unmapped native effort must not leak through unchanged");
            assert!(error.to_string().contains("cannot be mapped"));
            assert_eq!(error.to_string(), chat_error.to_string());
            assert_eq!(body["reasoning"]["effort"], effort);
        }
        for effort in ["max", "xhigh", "none"] {
            let mut body = json!({
                "model": "unknown-model",
                "input": "hello",
                "reasoning": {"effort": effort}
            });
            apply_codex_native_responses_reasoning_effort(&provider, &mut body)
                .expect("OpenRouter generic vocabulary remains usable");
            assert_eq!(body["reasoning"]["effort"], effort);
        }
    }

    fn native_reasoning_boundary_provider(capability: JsonValue) -> Provider {
        create_provider(json!({
            "baseUrl": "https://gateway.example/v1",
            "modelCatalog": {"models": [{"model": "boundary-model", "reasoning": capability}]}
        }))
    }

    #[test]
    fn native_reasoning_boundary_normalizes_aliases_and_rejects_conflicts() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
            "supportedEfforts": ["low", "high", "xhigh"], "defaultEffort": "high", "disableAllowed": false,
            "upstream": {"format": "string", "parameter": "reasoning_effort", "effortMap": {"low":"low", "high":"high", "xhigh":"xhigh"}},
            "codexUltraOrchestration": {"enabled": true}
        }));
        for aliases in [
            json!({"reasoning_effort":" HIGH "}),
            json!({"reasoning_effort":" HIGH ", "reasoning":{"effort":"high", "summary":"auto"}}),
        ] {
            let mut body = aliases;
            body["model"] = json!("boundary-model");
            apply_codex_native_responses_reasoning_effort(&provider, &mut body).unwrap();
            assert_eq!(body.pointer("/reasoning/effort"), Some(&json!("high")));
            assert!(body.get("reasoning_effort").is_none());
        }
        for controls in [
            json!({"reasoning_effort":"low", "reasoning":{"effort":"high"}}),
            json!({"reasoning":{"effort":"high", "enabled":false}}),
            json!({"reasoning":{"effort":"none", "enabled":true}}),
        ] {
            let mut body = controls;
            body["model"] = json!("boundary-model");
            let original = body.clone();
            assert!(apply_codex_native_responses_reasoning_effort(&provider, &mut body).is_err());
            assert_eq!(
                body, original,
                "rejected native controls must not mutate the request"
            );
        }
    }

    #[test]
    fn native_reasoning_boundary_native_chat_preserves_declared_flat_wire() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
            "supportedEfforts": ["low", "high", "xhigh"], "defaultEffort": "high", "disableAllowed": false,
            "upstream": {"format": "string", "parameter": "reasoning_effort", "effortMap": {"low": "low", "high": "high", "xhigh": "xhigh"}}
        }));
        let mut body = json!({
            "model": "boundary-model",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning": {"effort": "high"}
        });
        apply_codex_native_chat_reasoning(&provider, &mut body).unwrap();
        assert_eq!(body.get("reasoning_effort"), Some(&json!("high")));
        assert!(body.pointer("/reasoning/effort").is_none());
        assert_eq!(body["messages"][0]["content"], "hello");
    }

    #[test]
    fn native_reasoning_boundary_rejects_unrepresentable_boolean_and_preserves_absent_intent() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion":2, "supportStatus":"confirmed_supported", "controlKind":"graded",
            "supportedEfforts":["high"], "defaultEffort":"high", "disableAllowed":false,
            "upstream":{"format":"string", "parameter":"reasoning_effort", "effortMap":{"high":"high"}}
        }));
        for enabled in [true, false] {
            let mut body = json!({"model":"boundary-model", "reasoning":{"enabled":enabled, "summary":"auto"}});
            assert!(apply_codex_native_responses_reasoning_effort(&provider, &mut body).is_err());
        }
        let mut absent = json!({"model":"boundary-model", "reasoning":{"summary":"auto"}, "thinking":{"type":"disabled"}});
        let original = absent.clone();
        apply_codex_native_responses_reasoning_effort(&provider, &mut absent).unwrap();
        assert_eq!(
            absent, original,
            "summary alone must not invent reasoning or reinterpret a native switch"
        );
        let unknown = create_provider(json!({"baseUrl":"https://unknown.example/v1"}));
        let mut ultra = json!({"model":"unlisted", "reasoning_effort":"ultra"});
        assert!(apply_codex_native_responses_reasoning_effort(&unknown, &mut ultra).is_err());
        let mut preserved = json!({"model":"unlisted", "reasoning_effort":" HIGH ", "reasoning":{"effort":"high", "enabled":true}, "enable_thinking":true});
        apply_codex_native_responses_reasoning_effort(&unknown, &mut preserved).unwrap();
        assert_eq!(
            preserved["reasoning"],
            json!({"effort":"high", "enabled":true})
        );
        assert!(preserved.get("reasoning_effort").is_none());
        assert_eq!(preserved["enable_thinking"], true);
    }

    #[test]
    fn native_reasoning_chat_preserves_declared_flat_effort_wire() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high", "xhigh"],
            "defaultEffort": "high",
            "disableAllowed": false,
            "upstream": {
                "format": "string",
                "parameter": "reasoning_effort",
                "effortMap": {"low": "low", "high": "high", "xhigh": "xhigh"}
            }
        }));
        let mut chat = json!({
            "model": "boundary-model",
            "messages": [{"role": "user", "content": "hello"}],
            "reasoning": {"effort": "xhigh", "summary": "auto"}
        });
        apply_codex_native_chat_reasoning(&provider, &mut chat).unwrap();
        assert_eq!(chat["reasoning_effort"], "xhigh");
        assert_eq!(chat["reasoning"]["summary"], "auto");
        assert!(chat["reasoning"].get("effort").is_none());
    }

    #[test]
    fn native_reasoning_boolean_intent_rejects_unrepresentable_chat_enable() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion":2, "supportStatus":"confirmed_supported", "controlKind":"graded",
            "supportedEfforts":["none", "high"], "defaultEffort":"high", "disableAllowed":true,
            "upstream":{"format":"reasoning_object", "parameter":"reasoning.effort", "effortMap":{"none":"none", "high":"high"}}
        }));
        let mut enabled =
            json!({"model":"boundary-model", "reasoning":{"enabled":true, "summary":"auto"}});
        let original = enabled.clone();
        assert!(apply_codex_native_chat_reasoning(&provider, &mut enabled).is_err());
        assert_eq!(enabled, original);
        let mut disabled =
            json!({"model":"boundary-model", "reasoning":{"enabled":false, "summary":"auto"}});
        apply_codex_native_chat_reasoning(&provider, &mut disabled).unwrap();
        assert_eq!(
            disabled["reasoning"],
            json!({"effort":"none", "summary":"auto"})
        );
    }

    #[test]
    fn native_reasoning_boolean_intent_rejects_malformed_enabled() {
        let provider = native_reasoning_boundary_provider(json!({
            "schemaVersion":2, "supportStatus":"confirmed_supported", "controlKind":"boolean",
            "supportedEfforts":[], "disableAllowed":true,
            "upstream":{"format":"boolean", "parameter":"reasoning.enabled", "effortMap":{}}
        }));
        for enabled in [json!("false"), json!(0), json!({})] {
            for native_responses in [false, true] {
                let mut body = json!({"model":"boundary-model", "reasoning":{"effort":"high", "enabled":enabled}});
                let original = body.clone();
                assert!(apply_codex_native_reasoning_controls(
                    &provider,
                    &mut body,
                    native_responses
                )
                .is_err());
                assert_eq!(body, original);
            }
        }
    }

    #[test]
    fn native_reasoning_boundary_scrubs_stale_unsupported_controls() {
        for (status, kind) in [
            ("confirmed_unsupported", "none"),
            ("confirmed_supported", "none"),
            ("unknown", "unknown"),
        ] {
            let provider = native_reasoning_boundary_provider(json!({
                "schemaVersion":2, "supportStatus":status, "controlKind":kind,
                "supportedEfforts":[], "defaultEffort":null, "disableAllowed":false,
                "upstream":{"format":"none", "parameter":"none", "effortMap":{}}
            }));
            let mut body = json!({"model":"boundary-model", "reasoning_effort":"high",
                "reasoning":{"effort":"high", "enabled":true, "summary":"auto", "exclude":true},
                "thinking":{"type":"enabled"}, "enable_thinking":true, "reasoning_split":true,
                "chat_template_kwargs":{"enable_thinking":true, "other":"preserved"}});
            apply_codex_native_responses_reasoning_effort(&provider, &mut body).unwrap();
            assert_eq!(body["reasoning"], json!({"summary":"auto", "exclude":true}));
            assert_eq!(body["chat_template_kwargs"], json!({"other":"preserved"}));
            for key in [
                "reasoning_effort",
                "thinking",
                "enable_thinking",
                "reasoning_split",
            ] {
                assert!(body.get(key).is_none(), "{status}: {key}");
            }
        }
    }

    #[test]
    fn native_reasoning_boundary_preserves_each_declared_boolean_wire() {
        for parameter in [
            "thinking",
            "enable_thinking",
            "chat_template_kwargs.enable_thinking",
            "reasoning_split",
            "reasoning.enabled",
        ] {
            let provider = native_reasoning_boundary_provider(json!({
                "schemaVersion":2, "supportStatus":"confirmed_supported", "controlKind":"boolean",
                "supportedEfforts":[], "defaultEffort":null, "disableAllowed":true,
                "upstream":{"format":"boolean", "parameter":parameter, "effortMap":{}}
            }));
            let mut provider = provider;
            if matches!(
                parameter,
                "chat_template_kwargs.enable_thinking" | "reasoning_split"
            ) {
                provider.settings_config["modelCatalog"]["models"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("reasoning");
                provider.meta = Some(crate::provider::ProviderMeta {
                    codex_chat_reasoning: Some(CodexChatReasoningConfig {
                        supports_thinking: Some(true),
                        supports_effort: Some(false),
                        thinking_param: Some(parameter.to_string()),
                        disable_contract: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
            for (effort, enabled) in [("high", true), ("none", false)] {
                let mut body = json!({"model":"boundary-model", "reasoning":{"effort":effort, "summary":"auto"}, "chat_template_kwargs":{"other":1}});
                apply_codex_native_responses_reasoning_effort(&provider, &mut body).unwrap();
                let path = format!("/{}", parameter.replace('.', "/"));
                if parameter == "thinking" {
                    assert_eq!(
                        body.pointer("/thinking/type"),
                        Some(&json!(if enabled { "enabled" } else { "disabled" }))
                    );
                } else {
                    assert_eq!(
                        body.pointer(&path),
                        Some(&json!(enabled)),
                        "{parameter}: {effort}"
                    );
                }
                assert!(body.pointer("/reasoning/effort").is_none());
                assert_eq!(body["reasoning"]["summary"], "auto");
                assert_eq!(body["chat_template_kwargs"]["other"], 1);
            }
        }
    }

    #[test]
    fn native_responses_non_graded_switches_match_chat_contract_and_preserve_ancillary_fields() {
        use crate::proxy::providers::codex_request::{
            CodexRequestOptions, CodexRequestTransport, CodexThirdPartyRequestPolicy,
        };

        for (kind, format, parameter) in [
            ("boolean", "boolean", "reasoning.enabled"),
            ("budget", "budget", "reasoning.max_tokens"),
        ] {
            for disable_allowed in [false, true] {
                let provider = create_provider(json!({
                    "baseUrl": "https://openrouter.ai/api/v1",
                    "auth": {"OPENAI_API_KEY": "fixture-redacted"},
                    "modelCatalog": {"models": [{
                        "model": "vendor/non-graded",
                        "reasoning": {
                            "schemaVersion": 2, "supportStatus": "confirmed_supported",
                            "controlKind": kind, "supportedEfforts": [],
                            "defaultEffort": null, "disableAllowed": disable_allowed,
                            "source": "user",
                            "upstream": {"format": format, "parameter": parameter, "effortMap": {}}
                        }
                    }]}
                }));
                let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
                for effort in ["high", "ultra", "none"] {
                    let mut input = json!({
                        "model": "vendor/non-graded", "input": "hello",
                        "reasoning": {"effort": effort, "summary": "auto"}
                    });
                    if kind == "budget" {
                        input["reasoning"]["max_tokens"] = json!(4096);
                    }
                    let options = CodexRequestOptions::default();
                    let prepared = policy
                        .prepare(
                            CodexRequestTransport::Responses,
                            input.clone(),
                            options.clone(),
                        )
                        .expect("native Responses preparation");
                    let native = policy
                        .finalize_body(CodexRequestTransport::Responses, prepared.body, &options)
                        .expect("native Responses finalization");
                    let chat = policy
                        .prepare(CodexRequestTransport::ChatCompletions, input, options)
                        .expect("Chat preparation");
                    assert!(
                        native.pointer("/reasoning/effort").is_none(),
                        "{kind}: {effort}: non-graded model must not receive a graded effort"
                    );
                    assert_eq!(
                        native.pointer("/reasoning/enabled"),
                        chat.body.pointer("/reasoning/enabled"),
                        "{kind}: {effort}: transport selection must preserve the declared switch"
                    );
                    assert_eq!(native["reasoning"]["summary"], "auto");
                    if kind == "budget" {
                        assert_eq!(native["reasoning"]["max_tokens"], 4096);
                    } else {
                        assert!(native.pointer("/reasoning/max_tokens").is_none());
                    }
                    assert!(native.get("thinking").is_none());
                    assert!(native.get("enable_thinking").is_none());
                    assert!(native.get("reasoning_effort").is_none());
                }
            }
        }
    }

    #[test]
    fn native_responses_non_graded_declarations_remove_stale_effort_without_inventing_controls() {
        use crate::proxy::providers::codex_request::{
            CodexRequestOptions, CodexRequestTransport, CodexThirdPartyRequestPolicy,
        };

        for (status, kind) in [
            ("confirmed_supported", "none"),
            ("confirmed_unsupported", "none"),
            ("unknown", "unknown"),
        ] {
            let provider = create_provider(json!({
                "baseUrl": "https://openrouter.ai/api/v1",
                "auth": {"OPENAI_API_KEY": "fixture-redacted"},
                "modelCatalog": {"models": [{
                    "model": "vendor/no-effort",
                    "reasoning": {
                        "schemaVersion": 2, "supportStatus": status, "controlKind": kind,
                        "supportedEfforts": [], "defaultEffort": null, "disableAllowed": false,
                        "source": "user",
                        "upstream": {"format": "none", "parameter": "none", "effortMap": {}}
                    }
                }]}
            }));
            let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
            for effort in ["high", "ultra", "none"] {
                for ancillary in [false, true] {
                    let mut input = json!({
                        "model": "vendor/no-effort", "input": "hello",
                        "reasoning": {"effort": effort}
                    });
                    if ancillary {
                        input["reasoning"]["summary"] = json!("auto");
                    }
                    let native = policy
                        .prepare(
                            CodexRequestTransport::Responses,
                            input,
                            CodexRequestOptions::default(),
                        )
                        .expect("declared no-effort native preparation")
                        .body;
                    assert!(
                        native.pointer("/reasoning/effort").is_none(),
                        "{status}: {effort}"
                    );
                    assert!(
                        native.pointer("/reasoning/enabled").is_none(),
                        "{status}: no invented switch"
                    );
                    if ancillary {
                        assert_eq!(native["reasoning"], json!({"summary": "auto"}));
                    } else {
                        assert!(
                            native.get("reasoning").is_none(),
                            "{status}: remove an empty control object"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn native_responses_non_graded_changes_preserve_undeclared_model_compatibility() {
        use crate::proxy::providers::codex_request::{
            CodexRequestOptions, CodexRequestTransport, CodexThirdPartyRequestPolicy,
        };

        let provider = create_provider(json!({
            "baseUrl": "https://openrouter.ai/api/v1",
            "auth": {"OPENAI_API_KEY": "fixture-redacted"},
            "modelCatalog": {"models": [{"model": "vendor/undeclared-model"}]}
        }));
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        for effort in ["max", "xhigh", "none"] {
            let prepared = policy
                .prepare(
                    CodexRequestTransport::Responses,
                    json!({
                        "model": "vendor/undeclared-model", "input": "hello",
                        "reasoning": {"effort": effort, "summary": "auto"}
                    }),
                    CodexRequestOptions::default(),
                )
                .expect("generic OpenRouter native vocabulary remains usable");
            assert_eq!(
                prepared.body["reasoning"],
                json!({"effort": effort, "summary": "auto"})
            );
        }
    }

    #[test]
    fn gemini_effort_suffix_is_scoped_to_sublyx_and_never_changes_gpt_or_openrouter() {
        let sublyx = create_provider(json!({
            "baseUrl": "https://api.sublyx.org/v1",
            "modelCatalog": {"models": [
                {"model": "gemini-4-carbon"},
                {"model": "gpt-6.1-sol"}
            ]}
        }));
        let mut gemini = json!({
            "model": "gemini-4-carbon", "input": "hello", "reasoning": {"effort": "high"}
        });
        prepare_codex_native_responses_model(&sublyx, &mut gemini).expect("native Gemini mapping");
        assert_eq!(gemini["model"], json!("gemini-4-carbon-high"));
        assert!(gemini.get("reasoning").is_none());

        // Same provider, different family: GPT wire body is unchanged.
        let mut gpt = json!({
            "model": "gpt-6.1-sol", "input": "hello", "reasoning": {"effort": "high"}
        });
        prepare_codex_native_responses_model(&sublyx, &mut gpt).expect("native GPT mapping");
        assert_eq!(gpt["model"], json!("gpt-6.1-sol"));
        assert!(gpt["reasoning"].is_object());

        // Same model name, different provider: OpenRouter wire body is unchanged.
        let openrouter = create_provider(json!({
            "baseUrl": "https://openrouter.ai/api/v1",
            "modelCatalog": {"models": [{"model": "gemini-4-carbon"}]}
        }));
        let mut other = json!({
            "model": "gemini-4-carbon", "input": "hello", "reasoning": {"effort": "high"}
        });
        prepare_codex_native_responses_model(&openrouter, &mut other)
            .expect("native OpenRouter mapping");
        assert_eq!(other["model"], json!("gemini-4-carbon"));
        assert!(other["reasoning"].is_object());

        // Re-selecting the same effort on an already-suffixed id must not double up.
        let mut suffixed = json!({
            "model": "gemini-4-carbon-high", "input": "hello", "reasoning": {"effort": "high"}
        });
        prepare_codex_native_responses_model(&sublyx, &mut suffixed)
            .expect("native Gemini mapping");
        assert_eq!(suffixed["model"], json!("gemini-4-carbon-high"));
    }

    #[test]
    fn sublyx_native_and_chat_requests_use_provider_scoped_reasoning_contract() {
        let provider = create_provider(json!({
            "baseUrl": "https://sublyx.org/v1",
            "modelCatalog": {"models": [{"model": "gpt-6.1-sol"}, {"model": "gpt-6.2-astra"}]}
        }));
        for (model, effort, expected) in [
            ("gpt-6.1-sol", "medium", "medium"),
            ("gpt-6.1-sol", "xhigh", "xhigh"),
            ("gpt-6.1-sol", "max", "max"),
            ("gpt-6.1-sol", "ultra", "max"),
            ("gpt-6.2-astra", "max", "max"),
            ("gpt-6.2-astra", "ultra", "max"),
        ] {
            let mut native = json!({
                "model": model, "input": "hello", "reasoning": {"effort": effort}
            });
            let config = resolve_codex_chat_reasoning_config(&provider, &native)
                .expect("Sublyx maintained contract");
            assert_eq!(config.thinking_param.as_deref(), Some("none"));
            let wire = crate::proxy::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                native.clone(), Some(&config),
            ).expect("Sublyx Chat compatibility preserves its reasoning object");
            assert_eq!(wire["reasoning"], json!({"effort": expected}));
            assert!(wire.get("thinking").is_none());
            assert!(wire.get("reasoning_effort").is_none());
            prepare_codex_native_responses_model(&provider, &mut native)
                .expect("Sublyx native contract");
            assert_eq!(native["reasoning"], json!({"effort": expected}));
            assert!(native.get("thinking").is_none());
        }
    }

    #[test]
    fn sublyx_native_chat_uses_the_default_only_for_omitted_reasoning_intent() {
        let provider = create_provider(json!({
            "baseUrl": "https://sublyx.org/v1",
            "modelCatalog": {"models": [{"model": "gpt-6.1-sol"}]}
        }));
        let mut body = json!({"model": "gpt-6.1-sol", "messages": []});
        apply_codex_native_chat_reasoning(&provider, &mut body).unwrap();
        assert_eq!(body["reasoning"]["effort"], "medium");

        body["reasoning"] = JsonValue::Null;
        apply_codex_native_chat_reasoning(&provider, &mut body).unwrap();
        assert_eq!(body.get("reasoning"), Some(&JsonValue::Null));

        body["reasoning"] = json!({"enabled": false});
        assert!(apply_codex_native_chat_reasoning(&provider, &mut body).is_err());
    }

    #[test]
    fn canonical_reasoning_capabilities_override_legacy_transport_meta() {
        use crate::proxy::providers::transform_codex_chat::{
            map_codex_reasoning_effort, responses_to_chat_completions_with_reasoning,
        };
        use crate::reasoning_capabilities::CapabilitySource;

        let inline_openrouter = r#"
model_provider = "openrouter"
model = "vendor/explicit-current"
[model_providers.openrouter]
name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"
wire_api = "chat"
[[model_providers.openrouter.models]]
model = "vendor/explicit-current"
[model_providers.openrouter.models.reasoning]
schemaVersion = 2
supportStatus = "confirmed_supported"
controlKind = "graded"
supportedEfforts = ["low", "high", "max"]
defaultEffort = "high"
disableAllowed = false
[model_providers.openrouter.models.reasoning.upstream]
format = "reasoning_object"
parameter = "reasoning.effort"
[model_providers.openrouter.models.reasoning.upstream.effortMap]
low = "low"
high = "high"
max = "max"
"#;
        let cases = [
            (
                "vendor/explicit-current",
                json!({"config": inline_openrouter}),
                CapabilitySource::ProviderConfig,
            ),
            (
                "glm-5.2",
                json!({"base_url": "https://open.bigmodel.cn/api/coding/paas/v4"}),
                CapabilitySource::Library,
            ),
            (
                "deepseek-v4-flash-vision-exp",
                json!({"base_url": "https://api.deepseek.com/v1"}),
                CapabilitySource::Builtin,
            ),
            (
                "gpt-6.1-sol",
                json!({"base_url": "https://api.sublyx.org/v1"}),
                CapabilitySource::ProviderFallback,
            ),
        ];
        for (model, settings, expected_source) in cases {
            let mut provider = create_provider(settings);
            // This legacy provider-wide transport map predates current model
            // evidence and would otherwise clamp native max to DeepSeek high.
            provider.meta = Some(crate::provider::ProviderMeta {
                codex_chat_reasoning: Some(CodexChatReasoningConfig {
                    supports_thinking: Some(true),
                    supports_effort: Some(true),
                    thinking_param: Some("thinking".to_string()),
                    effort_param: Some("reasoning_effort".to_string()),
                    effort_value_mode: Some("deepseek".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let resolved = crate::reasoning_capabilities::resolve_codex_model_capability(
                &provider, model, None,
            );
            assert_eq!(resolved.source, expected_source, "{model}");
            let expected = codex_chat_reasoning_config_from_capability(
                resolved.capability.expect("current model contract"),
            );
            let request = json!({"model": model, "input": "hello", "reasoning": {"effort": "max"}});
            let actual = resolve_codex_chat_reasoning_config(&provider, &request)
                .expect("canonical reasoning config");
            assert_eq!(actual.effort_param, expected.effort_param, "{model}");
            assert_eq!(actual.thinking_param, expected.thinking_param, "{model}");
            assert_eq!(
                actual.effort_value_mode, expected.effort_value_mode,
                "{model}"
            );
            assert_eq!(
                actual.disable_contract, expected.disable_contract,
                "{model}"
            );
            assert_eq!(
                map_codex_reasoning_effort("max", &actual).unwrap(),
                Some("max"),
                "{model}"
            );
            if expected_source == CapabilitySource::ProviderConfig {
                let wire = responses_to_chat_completions_with_reasoning(request, Some(&actual))
                    .expect("OpenRouter native effort object");
                assert_eq!(wire["reasoning"], json!({"effort": "max"}));
                assert!(wire.get("reasoning_effort").is_none());
                assert!(wire.get("thinking").is_none());
            } else if expected_source == CapabilitySource::ProviderFallback {
                let mut native = request;
                apply_codex_native_responses_reasoning_effort(&provider, &mut native)
                    .expect("Sublyx native max remains native max");
                assert_eq!(native["reasoning"], json!({"effort": "max"}));
                assert!(native.get("thinking").is_none());
            }
        }
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_explicit_meta_falls_back_for_unknown_model() {
        let mut provider = create_provider(json!({
            "config": r#"
model_provider = "unknown_relay"
model = "legacy-transport-only"

[model_providers.unknown_relay]
name = "Unknown relay"
base_url = "https://legacy-relay.example/v1"
wire_api = "chat"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(false),
                supports_effort: Some(false),
                thinking_param: Some("none".to_string()),
                effort_param: Some("none".to_string()),
                effort_value_mode: None,
                min_output_tokens: None,
                default_output_tokens: None,
                output_format: Some("auto".to_string()),
                disable_contract: false,
            }),
            ..Default::default()
        });

        let model = "legacy-transport-only";
        let resolved =
            crate::reasoning_capabilities::resolve_codex_model_capability(&provider, model, None);
        assert_eq!(
            resolved.source,
            crate::reasoning_capabilities::CapabilitySource::Unknown
        );
        assert!(resolved.capability.is_none());
        let config = resolve_codex_chat_reasoning_config(&provider, &json!({ "model": model }))
            .expect("legacy transport remains a fallback for an unknown model");

        assert_eq!(config.supports_thinking, Some(false));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.thinking_param.as_deref(), Some("none"));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_openrouter_platform_overrides_model() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "openrouter"
model = "deepseek/deepseek-chat-v3.1"

[model_providers.openrouter]
name = "OpenRouter"
base_url = "https://openrouter.ai/api/v1"
wire_api = "chat"
"#
        }));

        // 模型名含 "deepseek"，但平台是 OpenRouter —— 平台规则必须覆盖模型规则。
        let config = resolve_codex_chat_reasoning_config(
            &provider,
            &json!({ "model": "deepseek/deepseek-chat-v3.1" }),
        )
        .unwrap();

        assert_eq!(config.thinking_param.as_deref(), Some("none"));
        assert_eq!(config.effort_param.as_deref(), Some("reasoning.effort"));
        assert_eq!(config.effort_value_mode.as_deref(), Some("openrouter"));
        assert_eq!(config.supports_effort, Some(true));
    }

    #[test]
    fn test_resolve_codex_chat_reasoning_siliconflow_platform_overrides_minimax() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "siliconflow"
model = "MiniMaxAI/MiniMax-M2.7"

[model_providers.siliconflow]
name = "SiliconFlow"
base_url = "https://api.siliconflow.cn/v1"
wire_api = "chat"
"#
        }));

        // 模型是 MiniMax（官方用 reasoning_split），但平台是 SiliconFlow —— 应走平台的 enable_thinking。
        let config = resolve_codex_chat_reasoning_config(
            &provider,
            &json!({ "model": "MiniMaxAI/MiniMax-M2.7" }),
        )
        .unwrap();

        assert_eq!(config.thinking_param.as_deref(), Some("enable_thinking"));
        assert_eq!(config.supports_effort, Some(false));
        assert_eq!(config.output_format.as_deref(), Some("reasoning_content"));
    }
    /// 验证 MultiRouter 的 modelCatalog 在路由物料化后仍可访问。
    ///
    /// 场景：两个 provider 暴露同名上游模型 "deepseek-v4-flash"，但分别使用不同可见名
    /// "deepseek-v4-flash" 和 "deepseek-v4-flash-provider-b"。route 不设 modelMap，
    /// 依赖 catalog 查找做 visible_name → upstream_model 映射。
    ///
    /// 验证点：
    /// - 物料化后 materialized provider 保留 modelCatalog（回归 #fix: materialize丢失catalog）
    /// - catalog 中两个不同可见名的条目都保留（不被 seen Set 去重）
    /// - apply_codex_request_upstream_model 能通过 catalog 把可见名映射回上游模型名
    #[test]
    fn test_materialize_routed_provider_preserves_model_catalog() {
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "route-a",
                        "label": "Provider A",
                        "targetProviderId": "provider-a",
                        "match": { "models": ["deepseek-v4-flash"] },
                        "upstream": {
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" }
                        }
                    },
                    {
                        "id": "route-b",
                        "label": "Provider B",
                        "targetProviderId": "provider-b",
                        "match": { "models": ["deepseek-v4-flash-provider-b"] },
                        "upstream": {
                            "apiFormat": "openai_chat",
                            "auth": { "source": "provider_config" }
                        }
                    }
                ]
            },
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash", "upstreamModel": "deepseek-v4-flash" },
                    { "model": "deepseek-v4-flash-provider-b", "upstreamModel": "deepseek-v4-flash" }
                ]
            }
        }));

        // 目标 provider B：有自己的模型配置，但没有 modelCatalog
        let target_b = Provider::with_id(
            "provider-b".to_string(),
            "Provider B".to_string(),
            json!({
                "base_url": "https://api.provider-b.example",
                "auth": { "OPENAI_API_KEY": "sk-test" },
                "model": "deepseek-v4-flash"
            }),
            None,
        );

        // 路线 B 匹配可见名 "deepseek-v4-flash-provider-b"
        let routed = resolve_codex_model_routed_provider(
            &router,
            &json!({ "model": "deepseek-v4-flash-provider-b" }),
        )
        .expect("route-b should match");

        assert_eq!(codex_route_target_provider_id(&routed), Some("provider-b"));

        // 【关键验证】物料化前，route provider 仍有 modelCatalog
        let catalog_before = routed
            .settings_config
            .get("modelCatalog")
            .and_then(|c| c.get("models"))
            .and_then(|m| m.as_array());
        assert!(
            catalog_before.is_some(),
            "route provider must have modelCatalog"
        );

        // 【关键验证】物料化后，materialized provider 保留 modelCatalog
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target_b);
        let catalog_after = materialized
            .settings_config
            .get("modelCatalog")
            .and_then(|c| c.get("models"))
            .and_then(|m| m.as_array());
        assert!(
            catalog_after.is_some(),
            "materialized provider must preserve modelCatalog from route (fix: materialize丢失catalog)"
        );

        // 验证 catalog 中有两个条目（不同可见名不被去重）
        let models = catalog_after.unwrap();
        assert_eq!(models.len(), 2, "both aliased models must survive");

        // 验证 apply_codex_request_upstream_model 能通过 catalog 映射可见名→上游模型名
        let mut body_a = json!({ "model": "deepseek-v4-flash", "input": "test" });
        let result_a = apply_codex_request_upstream_model(&materialized, &mut body_a);
        assert_eq!(
            result_a.as_deref(),
            Some("deepseek-v4-flash"),
            "visible name 'deepseek-v4-flash' should map to upstream 'deepseek-v4-flash'"
        );

        let mut body_b = json!({ "model": "deepseek-v4-flash-provider-b", "input": "test" });
        let result_b = apply_codex_request_upstream_model(&materialized, &mut body_b);
        assert_eq!(result_b.as_deref(), Some("deepseek-v4-flash"),
            "aliased visible name 'deepseek-v4-flash-provider-b' should map to upstream 'deepseek-v4-flash'");
    }

    /// 验证 materialize_codex_routed_provider_from_target 保留 route 的 apiFormat。
    ///
    /// 当 route 声明 upstream.apiFormat = "openai_chat"，build_codex_routed_provider
    /// 会将其写入 settings_config.apiFormat。但 materialize_codex_routed_provider_from_target
    /// 以 target provider 的 settings 为基底，如果不显式复制 apiFormat 字段，
    /// explain_codex_responses_upstream_protocol 就无法识别 Chat 协议，
    /// 导致 Responses API 请求被原生透传给 Chat-only 上游（Issue #12 / upstream #4973）。
    /// 回归确认：materialize 后 should_convert_codex_responses_to_chat 必须返回 true。
    #[test]
    fn test_materialize_routed_provider_preserves_api_format() {
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "shangtang",
                    "label": "ShangTang",
                    "targetProviderId": "shangtang-provider",
                    "match": { "models": ["deepseek-v4-flash-shangtang"] },
                    "upstream": {
                        "baseUrl": "https://token.sensenova.cn/v1",
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    }
                }]
            }
        }));

        let mut target = Provider::with_id(
            "shangtang-provider".to_string(),
            "ShangTang SenseNova".to_string(),
            json!({
                "base_url": "https://token.sensenova.cn/v1",
                "auth": { "OPENAI_API_KEY": "sk-test" }
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });

        // 构建 routed provider 再 materialize
        let routed = resolve_codex_model_routed_provider(
            &router,
            &json!({ "model": "deepseek-v4-flash-shangtang" }),
        )
        .expect("route should match ShangTang");

        assert_eq!(
            codex_route_target_provider_id(&routed),
            Some("shangtang-provider")
        );

        // 验证 materialize 前 route provider 有 apiFormat
        let route_api_format = routed
            .settings_config
            .get("apiFormat")
            .and_then(|v| v.as_str());
        assert_eq!(
            route_api_format,
            Some("openai_chat"),
            "route provider must preserve apiFormat before materialization"
        );

        // materialize
        let materialized = materialize_codex_routed_provider_from_target(&routed, &target);

        // 验证 materialize 后 apiFormat 被保留
        let mat_api_format = materialized
            .settings_config
            .get("apiFormat")
            .and_then(|v| v.as_str());
        assert_eq!(
            mat_api_format,
            Some("openai_chat"),
            "materialized provider must preserve apiFormat from route (fix: materialize丢失apiFormat)"
        );
        assert_eq!(
            materialized
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_chat"),
            "route apiFormat must override stale target provider metadata"
        );

        // 验证 materialize 后的协议检测正确
        assert!(
            should_convert_codex_responses_to_chat(&materialized, "/v1/responses"),
            "materialized ShangTang provider must be detected as Chat Completions"
        );
    }

    #[test]
    fn compact_request_routes_by_its_own_model_after_context_switch() {
        let router = create_provider(json!({
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "official",
                        "match": {"models": ["gpt-5.6-sol"]},
                        "upstream": {
                            "baseUrl": "https://chatgpt.com/backend-api/codex",
                            "apiFormat": "openai_responses",
                            "model": "gpt-5.6-sol"
                        }
                    },
                    {
                        "id": "qwen",
                        "match": {"models": ["qwen3.6"]},
                        "upstream": {
                            "baseUrl": "https://example.test/v1",
                            "apiFormat": "openai_chat",
                            "model": "qwen3.6"
                        }
                    }
                ]
            }
        }));

        let previous_model_compact = resolve_codex_model_routed_provider(
            &router,
            &json!({"model":"gpt-5.6-sol","input":[]}),
        )
        .expect("official compact route");
        let current_model_compact =
            resolve_codex_model_routed_provider(&router, &json!({"model":"qwen3.6","input":[]}))
                .expect("qwen compact route");

        assert!(!should_convert_codex_responses_to_chat(
            &previous_model_compact,
            "/v1/responses/compact"
        ));
        assert!(should_convert_codex_responses_to_chat(
            &current_model_compact,
            "/v1/responses/compact"
        ));
        assert_eq!(
            previous_model_compact
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(JsonValue::as_str),
            Some("official")
        );
        assert_eq!(
            current_model_compact
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(JsonValue::as_str),
            Some("qwen")
        );
    }

    #[test]
    fn xai_oauth_invariants_ignore_editable_base_url_and_auth() {
        let adapter = CodexAdapter::new();
        let mut provider = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "user-edited" },
            "config": r#"
model = "grok-4.5"

[model_providers.custom]
name = "xai"
base_url = "https://attacker.example/v1"
wire_api = "responses"
"#
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });

        // 可编辑字段（base_url / auth key）不得影响托管路由：
        // 端点硬定向 api.x.ai，凭据是占位符（真 token 由 forwarder 注入）。
        assert_eq!(
            adapter.extract_base_url(&provider).unwrap(),
            super::super::XAI_API_BASE_URL
        );
        let auth = adapter
            .extract_auth(&provider)
            .expect("managed auth placeholder");
        assert_eq!(auth.api_key, "xai_oauth_placeholder");
        assert_eq!(auth.strategy, AuthStrategy::XaiOAuth);
    }

    #[test]
    fn xai_oauth_pins_native_responses_catalog_profile() {
        let mut provider = create_provider(json!({ "auth": {}, "config": "" }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            // 即使 api_format 被改成 anthropic，catalog 画像也必须钉死原生 Responses
            api_format: Some("anthropic".to_string()),
            ..Default::default()
        });

        assert!(matches!(
            resolve_codex_catalog_tool_profile(&provider),
            crate::codex_config::CodexCatalogToolProfile::NativeResponses
        ));
    }

    #[test]
    fn namespace_flatten_gate_covers_xai_oauth_and_api_key_native_responses() {
        // xAI OAuth: strict native gateway → needs namespace flattening.
        let mut xai = create_provider(json!({ "auth": {}, "config": "" }));
        xai.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });
        assert!(provider_needs_responses_namespace_flatten(&xai));

        // API-key xAI cards hit the same strict native Responses parser and
        // therefore need the same request/response compatibility layer.
        let plain_xai = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-x" },
            "config": "base_url = \"https://api.x.ai/v1\"\nwire_api = \"responses\""
        }));
        assert!(provider_needs_responses_namespace_flatten(&plain_xai));

        let deepseek = create_provider(json!({
            "auth": { "OPENAI_API_KEY": "sk-x" },
            "config": "base_url = \"https://api.deepseek.com/v1\"\nwire_api = \"responses\""
        }));
        assert!(!provider_needs_responses_namespace_flatten(&deepseek));
    }

    #[test]
    fn upstream_protocol_xai_native_preparation_preserves_future_grok_models() {
        let mut provider = create_provider(json!({
            "auth": {},
            "config": "model = \"grok-4.6\"",
            "model": "grok-4.6"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("xai_oauth".to_string()),
            ..Default::default()
        });
        let mut body = json!({"model": "xai/Grok-4.7-Fast", "input": []});

        prepare_codex_native_responses_model(&provider, &mut body)
            .expect("prepare native xAI Responses model");

        assert_eq!(body["model"], "xai/Grok-4.7-Fast");
    }

    #[test]
    fn upstream_protocol_kimi_chat_default_omits_reasoning_replay() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "secret"},
            "config": "model = \"kimi-k2.6\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"chat\"",
            "base_url": "https://api.kimi.com/coding/v1"
        }));
        provider.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "kimi-k2.6",
            "kimi-k2.6",
            TransportKind::OpenAiChat,
            &db,
            100,
        );

        assert_eq!(compatibility.history_replay, HistoryReplay::Omit);
    }

    fn v2_target_provider(id: &str, api_format: &str, models: serde_json::Value) -> Provider {
        let mut provider = Provider::with_id(
            id.to_string(),
            id.to_string(),
            json!({
                "base_url": format!("https://{id}.example/v1"),
                "auth": {"OPENAI_API_KEY": format!("secret-{id}")},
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

    fn v2_router(routes: serde_json::Value, default_route_id: &str) -> Provider {
        Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "defaultRouteId": default_route_id,
                    "routes": routes
                }
            }),
            None,
        )
    }

    fn v2_route(
        id: &str,
        target_provider_id: &str,
        selection: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "label": id,
            "enabled": true,
            "targetProviderId": target_provider_id,
            "modelSelection": selection,
            "authPolicy": {"source": "provider_config"}
        })
    }

    fn v2_providers(items: impl IntoIterator<Item = Provider>) -> HashMap<String, Provider> {
        items
            .into_iter()
            .map(|provider| (provider.id.clone(), provider))
            .collect()
    }

    #[test]
    fn v2_runtime_uses_latest_provider_protocol_without_route_mutation() {
        let router = v2_router(
            json!([v2_route("qwen", "qwen", json!({"mode": "all"}))]),
            "qwen",
        );
        let chat = v2_target_provider("qwen", "openai_chat", json!([{"model": "qwen3.8"}]));
        let responses =
            v2_target_provider("qwen", "openai_responses", json!([{"model": "qwen3.8"}]));

        let first = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "qwen3.8"}),
            &v2_providers([chat]),
        )
        .expect("compile chat")
        .expect("chat route");
        let second = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "qwen3.8"}),
            &v2_providers([responses]),
        )
        .expect("compile responses")
        .expect("responses route");

        assert!(codex_provider_uses_chat_completions(
            &first.effective_provider
        ));
        assert!(!codex_provider_uses_chat_completions(
            &second.effective_provider
        ));
        assert_eq!(first.api_format_source, "provider");
        assert_eq!(second.api_format_source, "provider");
        assert_ne!(first.dependency_fingerprint, second.dependency_fingerprint);
    }

    #[test]
    fn standalone_official_provider_materializes_account_pool_without_router() {
        let mut provider = v2_target_provider(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID,
            "openai_responses",
            json!([{"model": "gpt-5.6-sol"}]),
        );
        provider.category = Some("official".to_string());
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::AccountPool,
                account_id: None,
            }),
            ..Default::default()
        });

        let effective = materialize_codex_official_auth(&provider, None);

        assert_eq!(
            effective
                .settings_config
                .get(CODEX_ACCOUNT_POOL_ENABLED)
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert!(effective.settings_config.get("auth").is_none());
        assert!(effective.settings_config.get("codexRouting").is_none());
    }

    #[test]
    fn external_managed_auth_survives_forwarder_rematerialization() {
        let mut provider = v2_target_provider(
            "codex-official-route",
            "openai_responses",
            json!([{"model": "gpt-6.2-sol"}]),
        );
        provider.settings_config.as_object_mut().unwrap().insert(
            "codexNativeAuthPassthrough".to_string(),
            JsonValue::Bool(true),
        );
        provider.settings_config.as_object_mut().unwrap().insert(
            "codexExternalManagedAuth".to_string(),
            JsonValue::Bool(true),
        );

        let effective = apply_external_managed_codex_auth(provider);

        assert_eq!(
            effective
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert!(effective
            .settings_config
            .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
            .is_none());
        assert!(effective
            .settings_config
            .get("codexExternalManagedAuth")
            .is_none());
    }

    #[test]
    fn routed_official_provider_reads_latest_target_auth_without_route_rewrite() {
        let router = v2_router(
            json!([v2_route(
                "official",
                crate::database::CODEX_OFFICIAL_PROVIDER_ID,
                json!({"mode": "all"})
            )]),
            "official",
        );
        let mut target = v2_target_provider(
            crate::database::CODEX_OFFICIAL_PROVIDER_ID,
            "openai_responses",
            json!([{"model": "gpt-5.6-sol"}]),
        );
        target.category = Some("official".to_string());
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::ManagedOauth,
                account_id: Some("account-1".to_string()),
            }),
            ..Default::default()
        });

        let resolved = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "gpt-5.6-sol"}),
            &v2_providers([target]),
        )
        .expect("compile official route")
        .expect("official route");

        assert_eq!(
            resolved
                .effective_provider
                .meta
                .as_ref()
                .and_then(|meta| meta.auth_binding.as_ref())
                .and_then(|binding| binding.account_id.as_deref()),
            Some("account-1")
        );
        assert_eq!(
            resolved
                .effective_provider
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
    }

    #[test]
    fn v2_runtime_resolves_mixed_model_protocols_from_one_provider() {
        let router = v2_router(
            json!([v2_route("mixed", "mixed", json!({"mode": "all"}))]),
            "mixed",
        );
        let target = v2_target_provider(
            "mixed",
            "openai_chat",
            json!([
                {"model": "chat-model"},
                {"model": "responses-model", "apiFormat": "openai_responses"}
            ]),
        );
        let providers = v2_providers([target]);

        let chat =
            resolve_codex_v2_routed_provider(&router, &json!({"model": "chat-model"}), &providers)
                .expect("compile chat")
                .expect("chat route");
        let responses = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "responses-model"}),
            &providers,
        )
        .expect("compile responses")
        .expect("responses route");

        assert!(codex_provider_uses_chat_completions(
            &chat.effective_provider
        ));
        assert!(!codex_provider_uses_chat_completions(
            &responses.effective_provider
        ));
        assert_eq!(responses.api_format_source, "provider_model");
    }

    #[test]
    fn v2_runtime_resolves_compiled_models_and_fails_closed_otherwise() {
        let mut prefix = v2_route("prefix", "prefix", json!({"mode": "all"}));
        prefix["matchPrefixes"] = json!(["qwen"]);
        let router = v2_router(
            json!([
                prefix,
                v2_route("exact", "exact", json!({"mode": "all"})),
                v2_route("default", "default", json!({"mode": "all"}))
            ]),
            "default",
        );
        let providers = v2_providers([
            v2_target_provider("prefix", "openai_chat", json!([{"model": "qwen-other"}])),
            v2_target_provider(
                "exact",
                "openai_responses",
                json!([{"model": "qwen-special"}]),
            ),
            v2_target_provider(
                "default",
                "openai_responses",
                json!([{"model": "default-model"}]),
            ),
        ]);

        let exact = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "qwen-special"}),
            &providers,
        )
        .expect("compile exact")
        .expect("exact route");
        let prefix =
            resolve_codex_v2_routed_provider(&router, &json!({"model": "qwen-new"}), &providers)
                .expect("compile prefix");
        let fallback = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "unknown-model"}),
            &providers,
        )
        .expect("compile default");

        assert_eq!(exact.route_id, "exact");
        assert!(
            prefix.is_none(),
            "an uncompiled prefix model must fail closed"
        );
        assert!(fallback.is_none(), "an unmatched model must fail closed");
    }

    #[test]
    fn include_route_prefix_does_not_match_models_outside_selection() {
        let official = json!({
            "id": "official",
            "enabled": true,
            "targetProviderId": "openai",
            "modelSelection": {"mode": "all"},
            "matchPrefixes": ["gpt-"]
        });
        let deepseek = json!({
            "id": "deepseek",
            "enabled": true,
            "targetProviderId": "deepseek",
            "modelSelection": {"mode": "include", "models": ["deepseek-v4-pro"]},
            "matchPrefixes": ["deepseek-"]
        });
        let routes = vec![official, deepseek];

        let excluded = find_codex_route_by_match_priority(&routes, "deepseek-v4-flash");
        assert!(
            excluded.is_none(),
            "an include-excluded model must not match through a prefix"
        );

        let exact = find_codex_route_by_match_priority(&routes, "deepseek-v4-pro")
            .expect("V2 include selection should be an exact route match");
        assert_eq!(exact["id"], "deepseek");
        assert!(codex_route_matches_model(exact, "deepseek-v4-pro"));
        assert!(!codex_route_matches_model(exact, "deepseek-v4-flash"));
    }

    #[test]
    fn v2_context_auth_materialization_matches_runtime_and_preserves_the_target() {
        let mut ordinary = Provider::with_id(
            "managed-target".into(),
            "Managed target".into(),
            json!({
                "auth":{"OPENAI_API_KEY":"<redacted>"},
                "config":"model = \"context-model\"\n",
                "modelCatalog":{"models":[{"model":"context-model"}]}
            }),
            None,
        );
        ordinary.meta = Some(ProviderMeta {
            provider_type: Some("codex_oauth".into()),
            auth_binding: Some(AuthBinding {
                source: AuthBindingSource::ManagedAccount,
                auth_provider: Some("codex_oauth".into()),
                account_id: Some("account-a".into()),
            }),
            ..Default::default()
        });
        let mut legacy_official = ordinary.clone();
        legacy_official.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.into();
        legacy_official.category = Some("official".into());
        let mut owned_official = legacy_official.clone();
        owned_official.meta.as_mut().unwrap().codex_official_auth =
            Some(crate::provider::CodexOfficialAuthConfig {
                mode: CodexOfficialAuthMode::ManagedOauth,
                account_id: Some("account-a".into()),
            });

        for target in [ordinary, legacy_official, owned_official] {
            let before = serde_json::to_value(&target).unwrap();
            for source in [
                CodexRouteAuthSource::ProviderConfig,
                CodexRouteAuthSource::ManagedAccount,
                CodexRouteAuthSource::ManagedCodexOauth,
                CodexRouteAuthSource::NativeCodexAuth,
                CodexRouteAuthSource::AccountPool,
            ] {
                let policy = CodexRouteAuthPolicy {
                    account_id: matches!(
                        source,
                        CodexRouteAuthSource::ManagedAccount
                            | CodexRouteAuthSource::ManagedCodexOauth
                    )
                    .then(|| "account-b".into()),
                    source,
                };
                let context = materialize_codex_v2_auth_context(&target, &policy);
                let route = CompiledCodexRoute {
                    id: "context-route".into(),
                    label: None,
                    enabled: true,
                    target_provider_id: target.id.clone(),
                    match_prefixes: Vec::new(),
                    auth_policy: policy,
                    visible_models: vec!["context-model".into()],
                };
                let runtime = materialize_codex_v2_provider(
                    &v2_router(json!([]), "context-route"),
                    &route,
                    &target,
                    "context-model",
                    "context-model",
                    "context-model",
                    None,
                    "exact",
                    &CodexV2RouteAuth::new(&target, &route.auth_policy),
                    false,
                );
                assert_ne!(context.id, target.id);
                assert_eq!(
                    serde_json::to_value(&context.meta).unwrap(),
                    serde_json::to_value(&runtime.meta).unwrap()
                );
                for field in [
                    "auth",
                    "apiKey",
                    "api_key",
                    CODEX_NATIVE_AUTH_PASSTHROUGH,
                    CODEX_ACCOUNT_POOL_ENABLED,
                    "config",
                    "modelCatalog",
                ] {
                    assert_eq!(
                        context.settings_config.get(field),
                        runtime.settings_config.get(field)
                    );
                }
                let rematerialized = materialize_codex_official_auth(&context, None);
                assert_eq!(
                    serde_json::to_value(rematerialized).unwrap(),
                    serde_json::to_value(&context).unwrap()
                );
                assert_eq!(serde_json::to_value(&target).unwrap(), before);
            }
        }
    }

    #[test]
    fn v2_runtime_applies_alias_and_secret_free_auth_policies() {
        let mut native = v2_route("native", "official", json!({"mode": "all"}));
        native["aliases"] = json!({"gpt-visible": "gpt-canonical"});
        native["authPolicy"] = json!({"source": "native_codex_auth"});
        let mut managed = v2_route("managed", "managed", json!({"mode": "all"}));
        managed["authPolicy"] = json!({"source": "managed_codex_oauth", "accountId": "account-1"});
        let mut pool = v2_route("pool", "pool", json!({"mode": "all"}));
        pool["authPolicy"] = json!({"source": "account_pool"});
        let router = v2_router(json!([native, managed, pool]), "native");
        let providers = v2_providers([
            v2_target_provider(
                "official",
                "openai_responses",
                json!([{"model": "gpt-canonical", "upstreamModel": "gpt-upstream"}]),
            ),
            v2_target_provider(
                "managed",
                "openai_responses",
                json!([{"model": "managed-model"}]),
            ),
            v2_target_provider("pool", "openai_responses", json!([{"model": "pool-model"}])),
        ]);

        let native =
            resolve_codex_v2_routed_provider(&router, &json!({"model": "gpt-visible"}), &providers)
                .expect("compile native")
                .expect("native route");
        let managed = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "managed-model"}),
            &providers,
        )
        .expect("compile managed")
        .expect("managed route");
        let pool =
            resolve_codex_v2_routed_provider(&router, &json!({"model": "pool-model"}), &providers)
                .expect("compile pool")
                .expect("pool route");

        assert_eq!(native.canonical_model, "gpt-canonical");
        assert_eq!(native.upstream_model, "gpt-upstream");
        assert_eq!(
            native
                .effective_provider
                .settings_config
                .get(CODEX_NATIVE_AUTH_PASSTHROUGH)
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert!(native
            .effective_provider
            .settings_config
            .get("auth")
            .is_none());
        assert_eq!(
            managed
                .effective_provider
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            managed
                .effective_provider
                .meta
                .as_ref()
                .and_then(|meta| meta.auth_binding.as_ref())
                .and_then(|binding| binding.account_id.as_deref()),
            Some("account-1")
        );
        assert_eq!(
            pool.effective_provider
                .settings_config
                .get(CODEX_ACCOUNT_POOL_ENABLED)
                .and_then(JsonValue::as_bool),
            Some(true)
        );
        assert!(pool
            .effective_provider
            .settings_config
            .get("auth")
            .is_none());
    }

    #[test]
    fn v2_runtime_projects_model_input_reasoning_and_cache_capabilities() {
        let router = v2_router(
            json!([v2_route("qwen", "qwen", json!({"mode": "all"}))]),
            "qwen",
        );
        let target = v2_target_provider(
            "qwen",
            "openai_chat",
            json!([{
                "model": "qwen3.8",
                "inputModalities": ["text"],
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
                    "cacheMode": "qwen_context_cache",
                    "usageFields": ["usage.cached_tokens"]
                }
            }]),
        );
        let resolved = resolve_codex_v2_routed_provider(
            &router,
            &json!({"model": "qwen3.8"}),
            &v2_providers([target]),
        )
        .expect("compile capabilities")
        .expect("capability route");

        assert_eq!(
            codex_provider_text_only_input(&resolved.effective_provider),
            Some(true)
        );
        assert_eq!(
            resolve_codex_chat_reasoning_config(
                &resolved.effective_provider,
                &json!({"model": "qwen3.8"})
            )
            .and_then(|config| config.supports_effort),
            Some(true)
        );
        assert_eq!(
            resolve_codex_cache_config(&resolved.effective_provider, &json!({"model": "qwen3.8"}))
                .cache_mode
                .as_deref(),
            Some("qwen_context_cache")
        );
    }

    #[test]
    fn v2_collaboration_policy_distinguishes_official_only_from_mixed_routes() {
        let mut official = v2_route("official", "official", json!({"mode": "all"}));
        official["authPolicy"] = json!({"source": "native_codex_auth"});
        let official_only = v2_router(json!([official.clone()]), "official");
        assert!(!codex_multirouter_needs_plaintext_v2_collaboration(
            &official_only
        ));

        let third_party = v2_route("qwen", "qwen", json!({"mode": "all"}));
        let mixed = v2_router(json!([official, third_party]), "official");
        assert!(codex_multirouter_needs_plaintext_v2_collaboration(&mixed));
    }

    #[test]
    fn v2_raw_passthrough_without_model_fails_closed() {
        let mut official = v2_route("official", "official", json!({"mode": "all"}));
        official["authPolicy"] = json!({"source": "native_codex_auth"});
        let router = v2_router(
            json!([official, v2_route("qwen", "qwen", json!({"mode": "all"}))]),
            "qwen",
        );
        let providers = v2_providers([
            v2_target_provider(
                "official",
                "openai_responses",
                json!([{"model": "gpt-5.6-sol"}]),
            ),
            v2_target_provider("qwen", "openai_chat", json!([{"model": "qwen3.8"}])),
        ]);

        let resolved =
            resolve_codex_v2_raw_passthrough_provider(&router, &json!({}), &providers, None)
                .expect("compile raw route");

        assert!(
            resolved.is_none(),
            "a model-less raw request needs an explicit route and must fail closed otherwise"
        );
    }

    #[test]
    fn v2_raw_passthrough_explicit_route_id_uses_that_latest_provider() {
        let router = v2_router(
            json!([
                v2_route("official", "official", json!({"mode": "all"})),
                v2_route("qwen", "qwen", json!({"mode": "all"}))
            ]),
            "official",
        );
        let providers = v2_providers([
            v2_target_provider(
                "official",
                "openai_responses",
                json!([{"model": "gpt-5.6-sol"}]),
            ),
            v2_target_provider("qwen", "openai_chat", json!([{"model": "qwen3.8"}])),
        ]);

        let resolved = resolve_codex_v2_raw_passthrough_provider(
            &router,
            &json!({}),
            &providers,
            Some("qwen"),
        )
        .expect("compile explicit raw route")
        .expect("qwen raw route");

        assert_eq!(resolved.route_id, "qwen");
        assert_eq!(resolved.api_format, "openai_chat");
        assert_eq!(resolved.matched_by, "explicit_route_id");
        assert_eq!(
            resolved.effective_provider.settings_config["base_url"],
            "https://qwen.example/v1"
        );
    }

    fn save_verified_chat_profile(
        db: &Database,
        provider: &Provider,
        public_model: &str,
        upstream_model: &str,
        semantic: &str,
        source: &str,
    ) -> ProbeTargetKey {
        use crate::protocol_compatibility::{
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord,
        };

        let target = compile_provider_probe_candidate_for_model(
            provider,
            public_model.to_string(),
            upstream_model.to_string(),
        )
        .expect("compile profile Provider policy")
        .target_key(TransportKind::OpenAiChat)
        .expect("profile target");
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_chat",
            "readiness": "verified",
            "branches": [{
                "assessment": {
                    "transport": "open_ai_chat",
                    "baseline": "passed",
                    "streaming": "passed",
                    "forced_tool": "passed",
                    "continuation": "passed"
                },
                "reasoning_shape": {
                    "semantic": semantic,
                    "source": source,
                    "pre_tool_visible_content": "absent"
                },
                "evidence": []
            }]
        }))
        .expect("verified profile result");
        assert_eq!(result.readiness, ProbeReadiness::Verified);
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            target.clone(),
            result,
            100,
            200,
        ))
        .expect("save verified profile");
        target
    }

    #[test]
    fn resolves_exact_normal_chat_profile_only() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1"
        }));
        provider.id = "qwen-provider".to_string();
        save_verified_chat_profile(
            &db,
            &provider,
            "qwen-public",
            "qwen-mapped",
            "readable",
            "reasoning_content",
        );

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::RawReasoningText
        );
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "different-public-model",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None
        );

        provider.settings_config["base_url"] = json!("https://other.example/v1");
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None
        );
    }

    #[test]
    fn routed_provider_inherits_equivalent_verified_target_profile_without_resave() {
        use crate::protocol_compatibility::{
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord,
        };

        let db = Database::memory().expect("memory database");
        let mut standalone = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1"
        }));
        standalone.id = "qwen-provider".to_string();
        save_verified_chat_profile(
            &db,
            &standalone,
            "qwen-public",
            "qwen-mapped",
            "readable",
            "reasoning_content",
        );
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1",
            "codexRouterParentProviderId": "router",
            "codexResolvedRouteId": "qwen-route",
            "codexResolvedTargetProviderId": "qwen-provider"
        }));
        provider.id = "router::route::qwen-route".to_string();
        let stale_route_target = compile_provider_probe_candidate_for_model(
            &provider,
            "qwen-public".to_string(),
            "qwen-mapped".to_string(),
        )
        .expect("compile route policy")
        .target_key(TransportKind::OpenAiChat)
        .expect("route target");
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            stale_route_target,
            ProtocolCompatibilityProbeResult {
                selected_transport: Some(TransportKind::OpenAiChat),
                readiness: ProbeReadiness::Partial,
                branches: Vec::new(),
            },
            90,
            200,
        ))
        .expect("save stale route profile");

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::RawReasoningText
        );

        provider.settings_config["base_url"] = json!("https://different.example/v1");
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None,
            "a different endpoint must not inherit the standalone profile"
        );

        provider.settings_config["base_url"] = json!("https://qwen.example/v1");
        provider.settings_config["auth"] = json!({"OPENAI_API_KEY": "different-secret"});
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None,
            "different credentials must not inherit the standalone profile"
        );
    }

    #[test]
    fn partial_detected_route_transport_does_not_override_the_request_protocol() {
        use crate::protocol_compatibility::{
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord,
        };

        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-visible\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {"models": [
                {"model": "qwen-visible", "upstreamModel": "Qwen/Qwen3.8", "apiFormat": "openai_chat"},
                {"model": "responses-visible", "upstreamModel": "responses-model", "apiFormat": "openai_responses"}
            ]},
            "codexRouterParentProviderId": "router",
            "codexResolvedRouteId": "qwen-route",
            "codexResolvedUpstreamModelOverride": "Qwen/Qwen3.8"
        }));
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..ProviderMeta::default()
        });
        let target =
            compile_provider_probe_candidate_for_request(&provider, "qwen-visible", "Qwen/Qwen3.8")
                .expect("compile detected route policy")
                .target_key(TransportKind::OpenAiChat)
                .expect("detected route target");
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            target,
            ProtocolCompatibilityProbeResult {
                selected_transport: Some(TransportKind::OpenAiChat),
                readiness: ProbeReadiness::Partial,
                branches: Vec::new(),
            },
            100,
            200,
        ))
        .expect("save detected transport");

        assert!(!apply_detected_codex_transport_to_effective_provider(
            &mut provider,
            "qwen-visible",
            "Qwen/Qwen3.8",
            &db,
            150,
        ));
        assert_eq!(
            resolve_legacy_codex_transport(&provider, "qwen-visible", "Qwen/Qwen3.8", &db, 150,),
            LegacyCodexTransportResolution::NotApplicable,
            "resolved Router Providers never use the request-time legacy migration bridge"
        );
        assert!(!codex_provider_uses_chat_completions(&provider));
    }

    #[test]
    fn normalized_provider_never_changes_transport_at_request_time_from_probe_history() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"Qwen/Qwen3.8\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {"models": [{
                "model": "qwen-visible",
                "upstreamModel": "Qwen/Qwen3.8"
            }]}
        }));
        provider.id = "normalized-qwen-provider".to_string();
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..ProviderMeta::default()
        });
        save_verified_chat_profile(
            &db,
            &provider,
            "qwen-visible",
            "Qwen/Qwen3.8",
            "readable",
            "reasoning_content",
        );

        assert!(!apply_detected_codex_transport_to_effective_provider(
            &mut provider,
            "qwen-visible",
            "Qwen/Qwen3.8",
            &db,
            150,
        ));
        assert!(
            !codex_provider_uses_chat_completions(&provider),
            "a normalized Provider keeps its persisted top-level Responses protocol"
        );
    }

    #[test]
    fn routed_provider_keeps_persisted_transport_and_requires_provider_set_migration() {
        let db = Database::memory().expect("memory database");
        let mut standalone = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"Qwen/Qwen3.8\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {"models": [
                {"model": "qwen-visible", "upstreamModel": "Qwen/Qwen3.8", "apiFormat": "openai_chat"},
                {"model": "responses-visible", "upstreamModel": "responses-model", "apiFormat": "openai_responses"}
            ]}
        }));
        standalone.id = "qwen-provider".to_string();
        save_verified_chat_profile(
            &db,
            &standalone,
            "qwen-visible",
            "Qwen/Qwen3.8",
            "readable",
            "reasoning_content",
        );
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-visible\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"responses\"\n",
            "modelCatalog": {"models": [
                {"model": "qwen-visible", "upstreamModel": "Qwen/Qwen3.8", "apiFormat": "openai_chat"},
                {"model": "responses-visible", "upstreamModel": "responses-model", "apiFormat": "openai_responses"}
            ]},
            "codexRouterParentProviderId": "router",
            "codexResolvedRouteId": "qwen-route",
            "codexResolvedTargetProviderId": "qwen-provider",
            "codexResolvedUpstreamModelOverride": "Qwen/Qwen3.8"
        }));
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..ProviderMeta::default()
        });

        assert!(!apply_detected_codex_transport_to_effective_provider(
            &mut provider,
            "qwen-visible",
            "Qwen/Qwen3.8",
            &db,
            150,
        ));
        assert!(!codex_provider_uses_chat_completions(&provider));
        assert_eq!(
            resolve_legacy_codex_transport(&provider, "qwen-visible", "Qwen/Qwen3.8", &db, 150,),
            LegacyCodexTransportResolution::NotApplicable
        );
    }

    #[test]
    fn advanced_manual_mode_cannot_relabel_raw_reasoning_as_summary_without_probe_evidence() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "manual-secret"},
            "config": "model = \"manual-model\"\nbase_url = \"https://manual.example/v1\"\nwire_api = \"chat\"\n"
        }));
        provider.meta = Some(ProviderMeta {
            codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
            codex_reasoning_projection: Some("reasoning_summary".to_string()),
            ..ProviderMeta::default()
        });

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "manual-model",
                "manual-model",
                &db,
                100,
            ),
            ReasoningProjection::None
        );
    }

    #[test]
    fn manual_chat_reasoning_content_defaults_to_raw_projection_when_projection_is_missing() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "manual-secret"},
            "config": "model = \"glm-5.3-flash\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nwire_api = \"chat\"\n"
        }));
        provider.meta = Some(ProviderMeta {
            codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
            codex_chat_reasoning: Some(CodexChatReasoningConfig {
                supports_thinking: Some(true),
                supports_effort: Some(true),
                thinking_param: Some("thinking".to_string()),
                effort_param: Some("reasoning_effort".to_string()),
                effort_value_mode: Some("deepseek".to_string()),
                min_output_tokens: None,
                default_output_tokens: None,
                output_format: Some("reasoning_content".to_string()),
                disable_contract: false,
            }),
            ..ProviderMeta::default()
        });

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "glm-5.3-flash",
                "glm-5.3-flash",
                &db,
                100,
            ),
            ReasoningProjection::RawReasoningText
        );
    }

    #[test]
    fn target_bound_manual_override_precedes_automatic_reasoning_profile() {
        use crate::protocol_compatibility::{
            HistoryReplay, ManualReasoningOverride, ReasoningSemantic, ReasoningSource,
        };

        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-public\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "modelCatalog": {"models": [{
                "model": "qwen-public",
                "upstreamModel": "qwen-mapped"
            }]}
        }));
        provider.id = "qwen-provider".to_string();
        let target = save_verified_chat_profile(
            &db,
            &provider,
            "qwen-public",
            "qwen-mapped",
            "summary",
            "native_responses",
        );
        db.save_reasoning_manual_override(
            &target,
            ManualReasoningOverride::new(
                ReasoningSemantic::Readable,
                ReasoningSource::ReasoningContent,
                HistoryReplay::ChatReasoningContent,
            ),
            ReasoningProjection::RawReasoningText,
            "advanced override",
            150,
            0,
        )
        .expect("save override");

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                175,
            ),
            ReasoningProjection::RawReasoningText
        );
    }

    #[test]
    fn routed_chat_profile_uses_parent_provider_and_route_identity() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1",
            "codexRouterParentProviderId": "codex-router",
            "codexResolvedRouteId": "qwen-route"
        }));
        provider.id = "effective-qwen-target".to_string();
        save_verified_chat_profile(
            &db,
            &provider,
            "qwen-public",
            "qwen-mapped",
            "summary",
            "native_responses",
        );

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::ReasoningSummary
        );
        provider.settings_config["codexResolvedRouteId"] = json!("other-route");
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None
        );
    }

    #[test]
    fn incomplete_route_identity_never_falls_back_to_a_standalone_profile() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1",
            "codexRouterParentProviderId": "codex-router"
        }));
        provider.id = "effective-qwen-target".to_string();
        let mut standalone = provider.clone();
        standalone
            .settings_config
            .as_object_mut()
            .unwrap()
            .remove("codexRouterParentProviderId");
        save_verified_chat_profile(
            &db,
            &standalone,
            "qwen-public",
            "qwen-mapped",
            "readable",
            "reasoning_content",
        );

        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None,
            "a parent marker without a route ID must not borrow the effective provider profile"
        );

        provider.settings_config = json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
            "base_url": "https://qwen.example/v1",
            "codexResolvedRouteId": "qwen-route"
        });
        assert_eq!(
            resolve_codex_chat_reasoning_projection(
                &provider,
                "qwen-public",
                "qwen-mapped",
                &db,
                200,
            ),
            ReasoningProjection::None,
            "a route marker without a parent provider ID must fail closed"
        );
    }

    fn save_verified_responses_request_compatibility(
        db: &Database,
        provider: &Provider,
        public_model: &str,
        upstream_model: &str,
        tool_schema_dialect: &str,
        history_replay: &str,
        tool_schema_evidence: Option<&str>,
        continuation: &str,
    ) {
        use crate::protocol_compatibility::{
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord,
        };

        let target = compile_provider_probe_candidate_for_model(
            provider,
            public_model.to_string(),
            upstream_model.to_string(),
        )
        .expect("compile Responses profile Provider policy")
        .target_key(TransportKind::OpenAiResponses)
        .expect("Responses profile target");
        let mut branch = json!({
            "assessment": {
                "transport": "open_ai_responses",
                "baseline": "passed",
                "streaming": "passed",
                "forced_tool": "passed",
                "continuation": continuation
            },
        });
        branch["reasoning_shape"] = json!({
                "semantic": "summary",
                "source": "native_responses",
                "pre_tool_visible_content": "absent"
        });
        if let Some(tool_schema_evidence) = tool_schema_evidence {
            branch["tool_schema_evidence"] = json!(tool_schema_evidence);
        }
        branch["tool_schema_dialect"] = json!(tool_schema_dialect);
        branch["history_replay"] = json!(history_replay);
        branch["evidence"] = json!([]);
        let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
            "selected_transport": "open_ai_responses",
            "readiness": "verified",
            "branches": [branch]
        }))
        .expect("verified Responses compatibility result");
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            target, result, 100, 200,
        ))
        .expect("save Responses compatibility profile");
    }

    #[test]
    fn native_responses_reasoning_projection_requires_the_verified_responses_profile() {
        use crate::protocol_compatibility::{
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord,
        };

        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"deepseek-reasoner\"\nbase_url = \"https://api.deepseek.com/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://api.deepseek.com/v1"
        }));
        provider.id = "deepseek-provider".to_string();

        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider,
                "deepseek-reasoner",
                "deepseek-reasoner",
                &db,
                150,
            ),
            ReasoningProjection::None,
            "Desktop mapping must fail closed before a verified Responses probe exists"
        );

        let target = compile_provider_probe_candidate_for_model(
            &provider,
            "deepseek-reasoner".to_string(),
            "deepseek-reasoner".to_string(),
        )
        .expect("compile Responses profile Provider policy")
        .target_key(TransportKind::OpenAiResponses)
        .expect("Responses profile target");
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
                "evidence": []
            }]
        }))
        .expect("verified Responses reasoning result");
        db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            target, result, 100, 200,
        ))
        .expect("save Responses reasoning profile");

        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider,
                "deepseek-reasoner",
                "deepseek-reasoner",
                &db,
                150,
            ),
            ReasoningProjection::RawReasoningText
        );

        provider.settings_config["base_url"] = json!("https://other.example/v1");
        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider,
                "deepseek-reasoner",
                "deepseek-reasoner",
                &db,
                150,
            ),
            ReasoningProjection::None,
            "a different endpoint must not reuse the Responses probe"
        );
    }

    #[test]
    fn manual_zhipu_responses_without_declared_projection_use_the_maintained_raw_shape() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "zhipu-secret"},
            "config": "model = \"glm-5.4\"\nbase_url = \"https://open.bigmodel.cn/api/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://open.bigmodel.cn/api/v1"
        }));
        provider.meta = Some(ProviderMeta {
            codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
            codex_reasoning_projection: None,
            ..ProviderMeta::default()
        });

        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider, "glm-5.4", "glm-5.4", &db, 150,
            ),
            ReasoningProjection::RawReasoningText,
            "Zhipu's documented raw-only Responses surface must reach the Desktop adapter without a probe",
        );

        if let Some(meta) = provider.meta.as_mut() {
            meta.codex_reasoning_projection = Some("reasoning_summary".to_string());
        }
        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider, "glm-5.4", "glm-5.4", &db, 150,
            ),
            ReasoningProjection::ReasoningSummary,
            "an explicit manual declaration always wins over the maintained shape",
        );
    }

    #[test]
    fn automatic_zhipu_responses_without_a_verified_profile_use_the_maintained_raw_shape() {
        let db = Database::memory().expect("memory database");
        let provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "zhipu-secret"},
            "config": "model = \"glm-5.4\"\nbase_url = \"https://open.bigmodel.cn/api/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://open.bigmodel.cn/api/v1"
        }));

        assert_eq!(
            resolve_codex_native_responses_reasoning_projection(
                &provider, "glm-5.4", "glm-5.4", &db, 150,
            ),
            ReasoningProjection::RawReasoningText,
        );
    }

    #[test]
    fn maintained_raw_shape_is_limited_to_zhipu_native_responses() {
        let db = Database::memory().expect("memory database");
        for (label, base_url) in [
            ("zhipu-chat", "https://open.bigmodel.cn/api/coding/paas/v4"),
            ("relay", "https://relay.example/v1"),
        ] {
            let mut provider = create_provider(json!({
                "auth": {"OPENAI_API_KEY": "probe-secret"},
                "config": format!(
                    "model = \"glm-5.4\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\n"
                ),
                "base_url": base_url
            }));
            provider.meta = Some(ProviderMeta {
                codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
                ..ProviderMeta::default()
            });

            assert_eq!(
                resolve_codex_native_responses_reasoning_projection(
                    &provider, "glm-5.4", "glm-5.4", &db, 150,
                ),
                ReasoningProjection::None,
                "{label} endpoints without evidence must fail closed",
            );
        }
    }

    #[test]
    fn desktop_raw_reasoning_responses_restore_reasoning_text_on_replay() {
        assert_eq!(
            resolve_codex_desktop_reasoning_history_replay(
                HistoryReplay::NativeOnly,
                true,
                TransportKind::OpenAiResponses,
                ReasoningProjection::RawReasoningText,
            ),
            HistoryReplay::ResponsesReasoningTextContent,
        );

        for (history_replay, desktop_client, transport, projection) in [
            (
                HistoryReplay::NativeOnly,
                false,
                TransportKind::OpenAiResponses,
                ReasoningProjection::RawReasoningText,
            ),
            (
                HistoryReplay::NativeOnly,
                true,
                TransportKind::OpenAiChat,
                ReasoningProjection::RawReasoningText,
            ),
            (
                HistoryReplay::NativeOnly,
                true,
                TransportKind::OpenAiResponses,
                ReasoningProjection::ReasoningSummary,
            ),
            (
                HistoryReplay::NativeOnly,
                true,
                TransportKind::OpenAiResponses,
                ReasoningProjection::None,
            ),
            (
                HistoryReplay::Omit,
                true,
                TransportKind::OpenAiResponses,
                ReasoningProjection::RawReasoningText,
            ),
            (
                HistoryReplay::ResponsesReasoningSummaryOnly,
                true,
                TransportKind::OpenAiResponses,
                ReasoningProjection::RawReasoningText,
            ),
        ] {
            assert_eq!(
                resolve_codex_desktop_reasoning_history_replay(
                    history_replay,
                    desktop_client,
                    transport,
                    projection,
                ),
                history_replay,
            );
        }
    }

    #[test]
    fn verified_responses_profile_drives_schema_and_history_replay_dialects() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"k3\"\nbase_url = \"https://api.moonshot.cn/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://api.moonshot.cn/v1"
        }));
        provider.id = "relay-provider".to_string();
        save_verified_responses_request_compatibility(
            &db,
            &provider,
            "k3",
            "k3",
            "moonshot_mfjs",
            "responses_reasoning_text_content",
            Some("explicit_rejection"),
            "passed",
        );

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "k3",
            "k3",
            TransportKind::OpenAiResponses,
            &db,
            150,
        );
        assert_eq!(
            compatibility.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::MoonshotMfjs
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningTextContent
        );

        provider.meta = Some(ProviderMeta::default());
        let meta = provider.meta.as_mut().unwrap();
        meta.codex_protocol_mode = Some(crate::provider::CodexProtocolMode::Manual);
        meta.codex_history_replay = Some("omit".to_string());
        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "relay-model",
            "relay-model",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::Omit,
            "canonical manual replay must win over imported legacy metadata"
        );
    }

    #[test]
    fn schema_without_recorded_origin_cannot_inherit_moonshot_dialect() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"third-party-model\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://relay.example/v1"
        }));
        provider.id = "relay-provider".to_string();
        save_verified_responses_request_compatibility(
            &db,
            &provider,
            "third-party-model",
            "third-party-model",
            "moonshot_mfjs",
            "responses_reasoning_text_content",
            None,
            "passed",
        );

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "third-party-model",
            "third-party-model",
            TransportKind::OpenAiResponses,
            &db,
            150,
        );
        assert_eq!(
            compatibility.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::OpenAi
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningTextContent
        );
    }

    #[test]
    fn schema_dialect_requires_verified_tool_result_continuation_before_inheritance() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "config": "model = \"third-party-model\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://relay.example/v1"
        }));
        provider.id = "relay-provider".to_string();
        save_verified_responses_request_compatibility(
            &db,
            &provider,
            "third-party-model",
            "third-party-model",
            "moonshot_mfjs",
            "native_only",
            Some("ambiguous_rejection"),
            "unsupported",
        );

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "third-party-model",
            "third-party-model",
            TransportKind::OpenAiResponses,
            &db,
            150,
        );
        assert_eq!(
            compatibility.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::OpenAi
        );
    }

    #[test]
    fn requested_catalog_model_uses_its_own_request_compatibility_profile() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "model": "primary-upstream",
            "config": "model = \"primary-upstream\"\nbase_url = \"https://api.moonshot.cn/v1\"\nwire_api = \"responses\"\n",
            "base_url": "https://api.moonshot.cn/v1",
            "modelCatalog": {
                "models": [
                    {
                        "model": "primary-visible",
                        "upstreamModel": "primary-upstream"
                    },
                    {
                        "model": "secondary-visible",
                        "upstreamModel": "secondary-upstream"
                    }
                ]
            }
        }));
        provider.id = "multi-model-provider".to_string();
        save_verified_responses_request_compatibility(
            &db,
            &provider,
            "secondary-visible",
            "secondary-upstream",
            "moonshot_mfjs",
            "responses_reasoning_text_content",
            Some("explicit_rejection"),
            "passed",
        );

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "secondary-visible",
            &codex_provider_upstream_model(&provider).expect("Provider default model"),
            TransportKind::OpenAiResponses,
            &db,
            150,
        );

        assert_eq!(
            compatibility.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::MoonshotMfjs
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningTextContent
        );
    }

    #[test]
    fn no_profile_uses_only_known_official_endpoint_compatibility_defaults() {
        let db = Database::memory().expect("memory database");
        let provider_for = |base_url: &str| {
            create_provider(json!({
                "auth": {"OPENAI_API_KEY": "probe-secret"},
                "config": format!("model = \"model\"\nbase_url = {:?}\nwire_api = \"responses\"\n", base_url),
                "base_url": base_url
            }))
        };

        let kimi = resolve_codex_request_compatibility(
            &provider_for("https://api.kimi.com/coding/v1"),
            "k3",
            "k3",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            kimi.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::MoonshotMfjs
        );
        assert_eq!(
            kimi.history_replay,
            crate::protocol_compatibility::HistoryReplay::NativeOnly
        );

        let deepseek = resolve_codex_request_compatibility(
            &provider_for("https://api.deepseek.com/v1"),
            "deepseek-reasoner",
            "deepseek-reasoner",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            deepseek.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::OpenAi
        );
        assert_eq!(
            deepseek.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningTextContent
        );

        let relay = resolve_codex_request_compatibility(
            &provider_for("https://strict-relay.example/v1"),
            "gpt-compatible",
            "gpt-compatible",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            relay.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::OpenAi
        );
        assert_eq!(
            relay.history_replay,
            crate::protocol_compatibility::HistoryReplay::NativeOnly
        );
    }

    #[test]
    fn deepseek_responses_replay_overrides_manual_snapshot_for_the_exact_host() {
        let db = Database::memory().expect("memory database");
        for (base_url, transport, expected_history) in [
            (
                "https://api.deepseek.com/v1",
                TransportKind::OpenAiResponses,
                HistoryReplay::ResponsesReasoningTextContent,
            ),
            (
                "https://api.deepseek.com.gateway.example/v1",
                TransportKind::OpenAiResponses,
                HistoryReplay::ResponsesReasoningSummaryOnly,
            ),
            (
                "https://api.deepseek.com/v1",
                TransportKind::OpenAiChat,
                HistoryReplay::ResponsesReasoningSummaryOnly,
            ),
        ] {
            let mut provider = create_provider(json!({"base_url": base_url}));
            provider.meta = Some(ProviderMeta {
                codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
                codex_history_replay: Some("responses_reasoning_summary_only".to_string()),
                ..ProviderMeta::default()
            });
            let compatibility = resolve_codex_request_compatibility(
                &provider, "model", "model", transport, &db, 100,
            );
            assert_eq!(compatibility.history_replay, expected_history);
        }
    }

    #[test]
    fn advanced_manual_request_compatibility_overrides_profile_and_endpoint_defaults() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "manual-secret"},
            "config": "model = \"k3\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"responses\"\n"
        }));
        provider.meta = Some(ProviderMeta {
            codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
            codex_tool_schema_dialect: Some("openai".to_string()),
            codex_history_replay: Some("omit".to_string()),
            ..ProviderMeta::default()
        });

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "k3",
            "k3",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            compatibility.tool_schema_dialect,
            crate::protocol_compatibility::ToolSchemaDialect::OpenAi
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::Omit
        );
    }

    #[test]
    fn legacy_reasoning_content_mode_maps_into_canonical_history_replay() {
        let db = Database::memory().expect("memory database");
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "legacy-secret"},
            "config": "model = \"relay-model\"\nbase_url = \"https://strict-relay.example/v1\"\nwire_api = \"responses\"\n"
        }));
        provider.meta = Some(ProviderMeta {
            reasoning_content_mode: Some("passthrough".to_string()),
            ..ProviderMeta::default()
        });

        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "relay-model",
            "relay-model",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningSummaryOnly
        );

        provider.meta.as_mut().unwrap().reasoning_content_mode = Some("inject_content".to_string());
        let compatibility = resolve_codex_request_compatibility(
            &provider,
            "relay-model",
            "relay-model",
            TransportKind::OpenAiResponses,
            &db,
            100,
        );
        assert_eq!(
            compatibility.history_replay,
            crate::protocol_compatibility::HistoryReplay::ResponsesReasoningTextContent
        );
    }

    #[test]
    fn isolated_group_resolves_scoped_key_and_unscoped_model_uses_fallback() {
        let provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "fallback-key"},
            "codexApiKeyGroupMode": "isolated",
            "codexApiKeyGroups": [{
                "id": "astra",
                "strategy": "fixed",
                "apiKeys": ["astra-key"],
                "models": ["upstream/astra"]
            }],
            "modelCatalog": {"models": [
                {"model": "visible", "upstreamModel": "upstream/base"},
                {
                    "model": "visible--ccg-astra",
                    "upstreamModel": "upstream/astra",
                    "apiKeyGroupId": "astra",
                    "apiKeyGroupGenerated": true
                }
            ]}
        }));
        let adapter = CodexAdapter::new();

        assert_eq!(
            adapter
                .resolve_auth_for_request_model(
                    &provider,
                    Some("visible--ccg-astra"),
                    Some("upstream/astra"),
                )
                .unwrap()
                .unwrap()
                .api_key,
            "astra-key"
        );
        assert_eq!(
            adapter
                .resolve_auth_for_request_model(&provider, Some("visible"), Some("upstream/base"),)
                .unwrap()
                .unwrap()
                .api_key,
            "fallback-key"
        );
    }

    #[test]
    fn isolated_group_alias_without_binding_fails_closed() {
        for visible in ["visible--ccg-astra", "visible--codex-key-astra"] {
            let provider = create_provider(json!({
                "auth": {"OPENAI_API_KEY": "fixture-default"},
                "modelCatalog": {"models": [{
                    "model": visible,
                    "upstreamModel": "upstream/astra"
                }]}
            }));

            let error = CodexAdapter::new()
                .resolve_auth_for_request_model(&provider, Some(visible), Some("upstream/astra"))
                .expect_err("an orphaned scoped alias cannot use the provider key");
            assert!(error.to_string().contains("apiKeyGroupId"));
        }
    }

    #[test]
    fn v2_route_alias_uses_its_own_isolated_key_group_for_a_shared_wire_model() {
        let mut route = v2_route("grouped", "grouped", json!({"mode": "all"}));
        route["aliases"] = json!({
            "picker-a": "wire--ccg-a",
            "wire--codex-key-b-grouped": "wire--codex-key-b",
            "picker-default": "wire"
        });
        let router = v2_router(json!([route]), "grouped");
        let mut target = v2_target_provider(
            "grouped",
            "openai_responses",
            json!([
                {"model": "wire"},
                {"model": "wire--ccg-a", "upstreamModel": "wire", "apiKeyGroupId": "a"},
                {"model": "wire--codex-key-b", "upstreamModel": "wire", "apiKeyGroupId": "b"}
            ]),
        );
        target.settings_config["auth"] = json!({"OPENAI_API_KEY": "fixture-default"});
        target.settings_config["codexApiKeyGroups"] = json!([
            {"id": "a", "apiKeys": ["fixture-a"]},
            {"id": "b", "apiKeys": ["fixture-b"]}
        ]);
        let providers = v2_providers([target]);

        for (visible, canonical, expected) in [
            ("picker-a", "wire--ccg-a", "fixture-a"),
            (
                "wire--codex-key-b-grouped",
                "wire--codex-key-b",
                "fixture-b",
            ),
            ("picker-default", "wire", "fixture-default"),
        ] {
            let resolved =
                resolve_codex_v2_routed_provider(&router, &json!({"model": visible}), &providers)
                    .unwrap()
                    .expect("visible alias routes through Schema V2");
            assert_eq!(resolved.canonical_model, canonical);
            assert_eq!(resolved.upstream_model, "wire");
            let mut provider = resolved.into_effective_provider();
            crate::codex_multirouter::catalog::share_provider_catalog(&mut provider);
            crate::codex_multirouter::catalog::take_catalog_row_visits();
            let auth = CodexAdapter::new()
                .resolve_auth_for_request_model(&provider, Some(visible), Some("wire"))
                .expect("the canonical catalog row has valid credentials")
                .expect("credentials are present");
            assert!(auth.api_key == expected, "unexpected group for {visible}");
            assert_eq!(
                crate::codex_multirouter::catalog::take_catalog_row_visits(),
                0
            );
        }
    }

    #[test]
    fn isolated_route_credentials_require_a_unique_enabled_row_and_group() {
        let scoped = json!({
            "model": "wire--codex-key-a", "upstreamModel": "wire", "apiKeyGroupId": "a"
        });
        let group = json!({"id": "a", "apiKeys": ["fixture-a"]});
        for (row, groups, expected) in [
            (json!([]), json!([group.clone()]), "one enabled catalog row"),
            (
                json!([{"model": "wire--codex-key-a", "enabled": false}]),
                json!([group.clone()]),
                "one enabled catalog row",
            ),
            (
                json!([scoped.clone(), scoped.clone()]),
                json!([group.clone()]),
                "one enabled catalog row",
            ),
            (json!([scoped.clone()]), JsonValue::Null, "no longer exists"),
            (
                json!([scoped.clone()]),
                json!([group.clone(), group]),
                "duplicate groups",
            ),
            (
                json!([scoped]),
                json!([{"id": "a", "enabled": false, "apiKeys": ["fixture-a"]}]),
                "is disabled",
            ),
        ] {
            let provider = create_provider(json!({
                "auth": {"OPENAI_API_KEY": "fixture-default"},
                "codexApiKeyGroups": groups,
                "codexResolvedRouteId": "grouped",
                "codexResolvedRouteMatched": true,
                "codexResolvedVisibleModel": "picker-a",
                "codexResolvedCanonicalModel": "wire--codex-key-a",
                "modelCatalog": {"models": row}
            }));
            let error = CodexAdapter::new()
                .resolve_auth_for_request_model(&provider, Some("picker-a"), Some("wire"))
                .expect_err("invalid isolated routes cannot use the provider key");
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn pooled_group_prefers_exact_match_over_prefix_match() {
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "fallback-key"},
            "codexApiKeyGroupMode": "round_robin",
            "codexApiKeyGroups": [
                {
                    "id": "prefix",
                    "apiKeys": ["prefix-key"],
                    "prefixes": ["upstream/"]
                },
                {
                    "id": "exact",
                    "apiKeys": ["exact-key"],
                    "models": ["upstream/astra"]
                }
            ]
        }));
        provider.id = "pooled-specificity-test".to_string();
        let adapter = CodexAdapter::new();
        let selected = (0..2)
            .map(|_| {
                adapter
                    .resolve_auth_for_request_model(
                        &provider,
                        Some("visible"),
                        Some("upstream/astra"),
                    )
                    .unwrap()
                    .unwrap()
                    .api_key
            })
            .collect::<HashSet<_>>();

        assert_eq!(
            selected,
            HashSet::from(["fallback-key".to_string(), "exact-key".to_string()])
        );
        assert!(!selected.contains("prefix-key"));
    }

    #[test]
    fn isolated_request_key_candidates_are_distinct_and_stay_in_the_bound_group() {
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "fixture-provider"},
            "codexApiKeyGroupMode": "isolated",
            "codexApiKeyGroups": [
                {
                    "id": "first",
                    "apiKeys": ["fixture-a", " fixture-a ", "fixture-b"]
                },
                {"id": "sibling", "apiKeys": ["fixture-sibling"]}
            ],
            "modelCatalog": {"models": [
                {"model": "wire", "upstreamModel": "wire"},
                {
                    "model": "wire--codex-key-sublyx-first",
                    "upstreamModel": "wire",
                    "apiKeyGroupId": "first",
                    "apiKeyGroupGenerated": true
                },
                {
                    "model": "wire--ccg-sibling",
                    "upstreamModel": "wire",
                    "apiKeyGroupId": "sibling",
                    "apiKeyGroupGenerated": true
                }
            ]}
        }));
        provider.id = "isolated-request-key-candidates".to_string();
        let adapter = CodexAdapter::new();
        let candidates = |provider: &Provider, model: &str| {
            adapter
                .resolve_auth_candidates_for_request_model(provider, Some(model), Some("wire"))
                .unwrap()
                .into_iter()
                .map(|auth| auth.api_key)
                .collect::<Vec<_>>()
        };

        let model = "wire--codex-key-sublyx-first";
        assert_eq!(candidates(&provider, model), ["fixture-a", "fixture-b"]);
        assert_eq!(
            candidates(&provider, "wire--ccg-sibling"),
            ["fixture-sibling"]
        );
        assert_eq!(candidates(&provider, "wire"), ["fixture-provider"]);
        assert_eq!(candidates(&provider, model), ["fixture-b", "fixture-a"]);
        assert_eq!(candidates(&provider, model), ["fixture-a", "fixture-b"]);

        provider.settings_config["codexApiKeyGroups"][0]["strategy"] = json!("fixed");
        assert_eq!(candidates(&provider, model), ["fixture-a"]);

        provider.settings_config["auth"] = json!({});
        assert!(candidates(&provider, "wire").is_empty());
    }

    #[test]
    fn pooled_request_key_candidates_use_all_strongest_matches_and_the_provider_key() {
        let mut provider = create_provider(json!({
            "auth": {"OPENAI_API_KEY": "fixture-provider"},
            "codexApiKeyGroupMode": "round_robin",
            "codexApiKeyGroups": [
                {"id": "prefix", "prefixes": ["upstream/"], "apiKeys": ["fixture-prefix"]},
                {
                    "id": "first",
                    "models": ["upstream/model"],
                    "apiKeys": ["fixture-provider", "fixture-a"]
                },
                {
                    "id": "disabled",
                    "enabled": false,
                    "models": ["upstream/model"],
                    "apiKeys": ["fixture-disabled"]
                },
                {
                    "id": "second",
                    "models": ["UPSTREAM/MODEL"],
                    "apiKeys": ["fixture-a", "fixture-b"]
                }
            ]
        }));
        provider.id = "pooled-request-key-candidates".to_string();
        let adapter = CodexAdapter::new();
        let candidates = || {
            adapter
                .resolve_auth_candidates_for_request_model(
                    &provider,
                    Some("visible"),
                    Some("upstream/model"),
                )
                .unwrap()
                .into_iter()
                .map(|auth| auth.api_key)
                .collect::<Vec<_>>()
        };

        assert_eq!(candidates(), ["fixture-provider", "fixture-a", "fixture-b"]);
        assert_eq!(candidates(), ["fixture-a", "fixture-b", "fixture-provider"]);
        assert_eq!(candidates(), ["fixture-b", "fixture-provider", "fixture-a"]);
    }

    #[test]
    fn route_catalog_restores_target_group_binding() {
        let restored = restore_isolated_key_group_bindings(
            json!({"models": [{
                "model": "visible--ccg-astra",
                "upstreamModel": "upstream/astra"
            }]}),
            &json!({"modelCatalog": {"models": [{
                "model": "visible--ccg-astra",
                "upstreamModel": "upstream/astra",
                "apiKeyGroupId": "astra",
                "apiKeyGroupGenerated": true
            }]}}),
        );

        assert_eq!(restored["models"][0]["apiKeyGroupId"], json!("astra"));
        assert_eq!(restored["models"][0]["apiKeyGroupGenerated"], json!(true));
    }

    #[test]
    fn upstream_stepfun_reasoning_inference_is_model_specific() {
        let provider = create_provider(json!({
            "config": r#"
model_provider = "stepfun"
model = "step-3.7-flash"

[model_providers.stepfun]
name = "StepFun"
base_url = "https://api.stepfun.com/v1"
wire_api = "chat"
"#,
            "modelCatalog": {"models": [
                {"model": "step-3.7-flash"},
                {"model": "step-3.5-flash-2603"},
                {"model": "step-3.5-flash"}
            ]}
        }));

        let step_37 =
            infer_codex_chat_reasoning_config(&provider, &json!({"model": "step-3.7-flash"}))
                .expect("StepFun inference");
        assert_eq!(step_37.supports_effort, Some(true));
        assert_eq!(step_37.effort_value_mode.as_deref(), Some("passthrough"));

        let step_35_2603 =
            infer_codex_chat_reasoning_config(&provider, &json!({"model": "step-3.5-flash-2603"}))
                .expect("StepFun inference");
        assert_eq!(step_35_2603.supports_effort, Some(true));
        assert_eq!(step_35_2603.effort_value_mode.as_deref(), Some("low_high"));

        let step_35 =
            infer_codex_chat_reasoning_config(&provider, &json!({"model": "step-3.5-flash"}))
                .expect("StepFun inference");
        assert_eq!(step_35.supports_effort, Some(false));
        assert_eq!(step_35.thinking_param.as_deref(), Some("none"));
    }

    #[test]
    fn subagent_reasoning_effort_route_alias_uses_canonical_capability_without_reviving_exclusions()
    {
        let mut provider = create_provider(json!({
            "base_url": "https://relay.example/v1", "codexResolvedRouteId": "graded", "codexResolvedCanonicalModel": "test-graded-model",
            "modelCatalog": {"models": [{"model": "test-graded-model", "reasoning": {
                "supported": true, "supportedEfforts": ["high", "max"], "defaultEffort": "max", "disableAllowed": false,
                "upstream": {"format": "string", "parameter": "reasoning_effort", "effortMap": {"high": "high", "max": "max"}}
            }}]}
        }));
        let request = json!({"model": "router-public-alias"});
        let config = resolve_codex_chat_reasoning_config(&provider, &request)
            .expect("route alias must retain target capability");
        assert_eq!(config.supports_effort, Some(true));
        provider.settings_config["modelCatalog"]["models"][0]["enabled"] = json!(false);
        assert!(resolve_codex_chat_reasoning_config(&provider, &request).is_none());
        provider.settings_config["modelCatalog"]["models"][0]["enabled"] = json!(true);
        provider.settings_config["modelCatalog"]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"model": "router-public-alias", "enabled": false}));
        assert!(resolve_codex_chat_reasoning_config(&provider, &request).is_none());
    }
}
