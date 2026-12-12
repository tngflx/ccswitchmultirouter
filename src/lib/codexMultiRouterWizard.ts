import i18n from "@/i18n";
import { isUserCodexRoutingPlan as isCodexMultiRouterPlan } from "./codexProviderKind";
import type {
  CodexApiFormat,
  CodexCacheConfig,
  CodexCatalogModel,
  CodexModelCatalogConfig,
  CodexOfficialAuthConfig,
  CodexRoutingConfig,
  CodexRoutingConfigV2,
  CodexRoutingAuthPolicy,
  CodexRoutingRoute,
  CodexRoutingRouteV2,
  CodexSubagentVersion,
  Provider,
} from "@/types";
import type { CodexSubagentV2Profile } from "@/types/codexSubagentV2";
import {
  normalizeHostedToolsConfig,
  type HostedToolsConfig,
} from "./hostedTools";
import type { FetchedModel } from "@/lib/api/model-fetch";
import { readCodexProviderBaseUrl } from "@/lib/codexReasoningProviderIdentity";
import {
  codexPlanModelListAction,
  isCodexCatalogOnlyPlanModelFetch,
  isCodexVolcengineAgentPlanModelFetch,
} from "@/utils/codexPlanModelFetch";
import { normalizeCodexSubagentVersion } from "@/utils/codexSubagentVersion";
import { modelBindingIdentityValues } from "@/lib/modelIdentities";
import { buildCodexApiKeyGroupCatalog } from "@/components/providers/forms/codexApiKeyGroupRouting";
import {
  isCompleteCodexCatalogFetch,
  reconcileFetchedCodexCatalogRows,
} from "@/lib/codexCatalogReconciliation";
import { readCodexCatalogSettings } from "@/lib/codexCatalogSchema";
import {
  isGeneratedCodexApiKeyGroupModel,
  readCodexApiKeyGroupMode,
  readCodexApiKeyGroups,
} from "@/lib/codexApiKeyGroup";
import {
  buildCodexModelReferenceIndex,
  canonicalizeCodexModelReferences,
  resolveCodexRouteModelReference,
} from "@/lib/codexConfigSanitizer";

export const CODEX_MULTI_ROUTER_WIZARD_DISMISSED_KEY =
  "ccswitchmulti.codexMultiRouterWizard.dismissed";
export const CODEX_MULTI_ROUTER_DEFAULT_ID = "codex-multirouter";
export const CODEX_MULTI_ROUTER_DEFAULT_NAME = "Codex MultiRouter";
export const CODEX_MULTI_ROUTER_PROXY_BASE_URL = "http://127.0.0.1:15721/v1";

export interface WizardModelFetchConfig {
  baseUrl: string;
  apiKey: string;
  isFullUrl?: boolean;
  modelsUrl?: string;
  customUserAgent?: string;
  volcengineModelListAction?: string;
  volcengineAccessKeyId?: string;
  volcengineSecretAccessKey?: string;
}

export interface WizardPlanBuildResult {
  plan: Provider;
  sourceProviders: Provider[];
}

export interface WizardPlanBuildOptions {
  planId?: string;
  planName?: string;
  catalogModelOrder?: string[];
  spawnAgentModels?: string[];
  subagentVersion?: CodexSubagentVersion;
  hostedTools?: HostedToolsConfig;
  /**
   * Models whose Sub-Agent V2 roles should be disabled for this unsaved draft.
   * The profile remains intact so it can be re-enabled after its capability is
   * declared in the provider catalog.
   */
  disabledSubagentModels?: string[];
}

export interface WizardConfigIssue {
  providerId: string;
  providerName: string;
  reason: string;
}

export interface WizardModelNameCollision {
  upstreamModel: string;
  providerIds: string[];
  canonicalProviderIds: string[];
}

export type WizardConnectivityStatus = "pass" | "warn" | "fail" | "skipped";

export interface WizardConnectivityResult {
  providerId: string;
  providerName: string;
  model: string;
  status: WizardConnectivityStatus;
  canContinue: boolean;
  detail: string;
  recommendedApiFormat?: CodexApiFormat;
  url?: string;
  httpStatus?: number | null;
}

export interface WizardProtocolProbe {
  ok: boolean;
  detail: string;
  url?: string;
  httpStatus?: number | null;
}

// 读取 provider 上绑定的托管 Codex OAuth 账号；未绑定时交给后端使用默认账号。
export function readWizardCodexOAuthAccountId(
  provider: Provider,
): string | undefined {
  const meta = provider.meta as
    | (Provider["meta"] & {
        auth_binding?: { accountId?: string; account_id?: string };
      })
    | undefined;
  const authBinding = (meta?.authBinding ?? meta?.auth_binding) as
    { accountId?: string; account_id?: string } | undefined;
  const accountId = authBinding?.accountId ?? authBinding?.account_id;
  return typeof accountId === "string" && accountId.trim()
    ? accountId.trim()
    : undefined;
}

// 判断模型源是否是官方 Codex OAuth 路径；这类 provider 使用 ChatGPT 登录，不走 API Key + /models。
export function isWizardCodexOAuthSource(provider: Provider): boolean {
  const config = provider.settingsConfig ?? {};
  const meta = provider.meta as
    | (Provider["meta"] & {
        auth_binding?: {
          source?: string;
          authProvider?: string;
          auth_provider?: string;
        };
      })
    | undefined;
  const providerType = String(
    meta?.providerType ?? config.providerType ?? "",
  ).toLowerCase();
  const authBinding = (meta?.authBinding ?? meta?.auth_binding) as
    | {
        source?: string;
        authProvider?: string;
        auth_provider?: string;
      }
    | undefined;
  const authSource = String(
    authBinding?.source ?? config.auth?.source ?? "",
  ).toLowerCase();
  const authProvider = String(
    authBinding?.authProvider ??
      authBinding?.auth_provider ??
      config.auth?.authProvider ??
      config.auth?.auth_provider ??
      "",
  ).toLowerCase();
  const authMode = String(config.auth?.auth_mode ?? "").toLowerCase();
  const baseUrl = readWizardProviderBaseUrl(provider).toLowerCase();
  const idOrName = `${provider.id} ${provider.name}`.toLowerCase();
  return (
    provider.category === "official" ||
    providerType.includes("codex_oauth") ||
    authSource === "managed_codex_oauth" ||
    authProvider === "codex_oauth" ||
    authMode === "chatgpt" ||
    baseUrl.includes("chatgpt.com/backend-api/codex") ||
    idOrName === "openai openai" ||
    (idOrName.includes("openai") && idOrName.includes("official"))
  );
}

// 判断模型源是否是官方/OAuth 路径；这些 provider 必须通过 ChatGPT 专用接口获取目录。
function isOfficialCodexSource(provider: Provider): boolean {
  return isWizardCodexOAuthSource(provider);
}

// 读取 Codex provider 的真实持久化模型目录；缺失或结构异常时返回空目录，不能伪造 OAuth 模型权限。
function readWizardModelCatalogConfig(
  provider: Provider | null | undefined,
): Record<string, any> | undefined {
  return readCodexCatalogSettings(provider?.settingsConfig) as
    Record<string, any> | undefined;
}

export function readWizardModelCatalog(
  provider: Provider,
): CodexCatalogModel[] {
  const models = readWizardModelCatalogConfig(provider)?.models;
  if (!Array.isArray(models)) {
    return [];
  }
  return models.filter(
    (model): model is CodexCatalogModel =>
      typeof model === "object" &&
      model !== null &&
      typeof (model as CodexCatalogModel).model === "string" &&
      Boolean((model as CodexCatalogModel).model.trim()),
  );
}

export function readIncludedWizardModelCatalog(
  provider: Provider,
): CodexCatalogModel[] {
  return readWizardModelCatalog(provider).filter(
    (model) => model.enabled !== false,
  );
}

// 判断 provider 是否是 MultiRouter 方案；向导只把普通 provider 当作上游模型源。
export { isUserCodexRoutingPlan as isCodexMultiRouterPlan } from "./codexProviderKind";

export const DEFAULT_CODEX_OFFICIAL_AUTH: CodexOfficialAuthConfig = {
  mode: "desktop_current_login",
};

export function codexOfficialAuthRouteBinding(
  officialAuth: CodexOfficialAuthConfig,
): CodexRoutingAuthPolicy {
  switch (officialAuth.mode) {
    case "managed_oauth":
      return {
        source: "managed_codex_oauth",
        ...(officialAuth.accountId
          ? { accountId: officialAuth.accountId }
          : {}),
      };
    case "account_pool":
      return { source: "account_pool" };
    case "desktop_current_login":
    default:
      return { source: "native_codex_auth" };
  }
}

function officialAuthFromRoute(
  route: CodexRoutingRoute | CodexRoutingRouteV2,
): CodexOfficialAuthConfig | undefined {
  const auth =
    "authPolicy" in route
      ? route.authPolicy
      : "upstream" in route
        ? route.upstream?.auth
        : undefined;
  switch (auth?.source) {
    case "native_codex_auth":
      return { mode: "desktop_current_login" };
    case "managed_account":
    case "managed_codex_oauth":
      return {
        mode: "managed_oauth",
        ...(auth.accountId ? { accountId: auth.accountId } : {}),
      };
    case "account_pool":
      return { mode: "account_pool" };
    default:
      return undefined;
  }
}

export function inferCodexOfficialAuth(
  routing?: CodexRoutingConfig | CodexRoutingConfigV2 | null,
): CodexOfficialAuthConfig | undefined {
  if (routing && "officialAuth" in routing && routing.officialAuth) {
    return routing.officialAuth;
  }
  const inferred = (routing?.routes ?? [])
    .map(officialAuthFromRoute)
    .filter((auth): auth is CodexOfficialAuthConfig => Boolean(auth));
  if (inferred.length === 0) return undefined;
  const first = JSON.stringify(inferred[0]);
  return inferred.every((auth) => JSON.stringify(auth) === first)
    ? inferred[0]
    : undefined;
}

// 从 Codex provider 配置里读取模型列表/连通性探测可用的推理 API Key。
function readWizardProviderApiKey(provider: Provider): string {
  const config = provider.settingsConfig ?? {};
  const auth = config.auth ?? {};
  return String(
    auth.OPENAI_API_KEY ??
      config.apiKey ??
      config.api_key ??
      config.experimental_bearer_token ??
      "",
  ).trim();
}

// 从 provider 配置里提取可调用 /models 的参数；官方 OAuth provider 没有普通 Base URL 时会被跳过。
export function getWizardModelFetchConfig(
  provider: Provider,
): WizardModelFetchConfig | null {
  if (isWizardCodexOAuthSource(provider)) return null;
  const config = provider.settingsConfig ?? {};
  const baseUrl = readWizardProviderBaseUrl(provider);
  const accessKeyId = provider.meta?.usage_script?.accessKeyId;
  const secretAccessKey = provider.meta?.usage_script?.secretAccessKey;
  const apiKey = readWizardProviderApiKey(provider);
  const volcengineModelListAction = codexPlanModelListAction({
    baseUrl,
    partnerPromotionKey: provider.meta?.partnerPromotionKey,
    providerName: provider.name,
    apiKey,
    accessKeyId,
    secretAccessKey,
  });
  if (!baseUrl || (!apiKey && !volcengineModelListAction)) return null;
  return {
    baseUrl,
    apiKey,
    isFullUrl: Boolean(provider.meta?.isFullUrl ?? config.isFullUrl),
    modelsUrl:
      typeof config.modelsUrl === "string" ? config.modelsUrl : undefined,
    customUserAgent: provider.meta?.customUserAgent,
    ...(volcengineModelListAction
      ? {
          volcengineModelListAction,
          volcengineAccessKeyId: accessKeyId,
          volcengineSecretAccessKey: secretAccessKey,
        }
      : {}),
  };
}

// 判断 provider 是否已有可用于路由的真实模型目录。
export function hasWizardModelCatalog(provider: Provider): boolean {
  return readIncludedWizardModelCatalog(provider).length > 0;
}

// 从 Codex provider 配置中读取 Base URL，兼容已扁平化字段和原始 config.toml 字符串。
export function readWizardProviderBaseUrl(provider: Provider): string {
  return readCodexProviderBaseUrl(provider.settingsConfig) ?? "";
}

// 判断向导中的模型源是否属于只能使用内置目录的 Plan provider。
export function isWizardCatalogOnlyModelSource(provider: Provider): boolean {
  return isCodexCatalogOnlyPlanModelFetch({
    baseUrl: readWizardProviderBaseUrl(provider),
    partnerPromotionKey: provider.meta?.partnerPromotionKey,
    providerName: provider.name,
    apiKey: readWizardProviderApiKey(provider),
    accessKeyId: provider.meta?.usage_script?.accessKeyId,
    secretAccessKey: provider.meta?.usage_script?.secretAccessKey,
  });
}

// 判断向导中的模型源是否是火山 AgentPlan，供 UI 展示专用 OpenAPI 路径。
export function isWizardVolcengineAgentPlanModelSource(
  provider: Provider,
): boolean {
  return isCodexVolcengineAgentPlanModelFetch({
    baseUrl: readWizardProviderBaseUrl(provider),
    partnerPromotionKey: provider.meta?.partnerPromotionKey,
    providerName: provider.name,
  });
}

// 给状态机提供配置缺口列表；已有模型目录的 provider 可以继续进入路由预览，不强制要求 /models 可抓。
export function getWizardConfigIssues(
  providers: Provider[],
): WizardConfigIssue[] {
  return providers
    .filter((provider) => {
      if (isWizardCodexOAuthSource(provider)) return false;
      const hasCatalog = hasWizardModelCatalog(provider);
      if (isWizardCatalogOnlyModelSource(provider)) return !hasCatalog;
      return !getWizardModelFetchConfig(provider) && !hasCatalog;
    })
    .map((provider) => ({
      providerId: provider.id,
      providerName: provider.name,
      reason: isWizardCatalogOnlyModelSource(provider)
        ? i18n.t("codexWizardResult.planCredentialsMissing", {
            defaultValue:
              "The current plan has no inference API key or model-list credentials, and no usable modelCatalog.",
          })
        : i18n.t("codexWizardResult.credentialsMissing", {
            defaultValue:
              "Base URL/API key is missing, and no modelCatalog is available.",
          }),
    }));
}

export interface MergeFetchedWizardModelsOptions {
  preserveExistingSelection?: boolean;
  completeRemoteCatalog?: boolean;
}

export function projectWizardCredentialAliases(
  provider: Provider,
  models: CodexCatalogModel[],
): CodexCatalogModel[] {
  const groups = readCodexApiKeyGroups(provider.settingsConfig);
  const mode = readCodexApiKeyGroupMode(provider.settingsConfig);
  const generated = (model: CodexCatalogModel) =>
    isGeneratedCodexApiKeyGroupModel(model);
  const baseModels = models.filter((model) => !generated(model));
  if (groups.length === 0 || mode !== "isolated") return baseModels;

  const projected = buildCodexApiKeyGroupCatalog(
    models,
    groups,
    mode,
    provider.name,
  );
  const projectedIds = new Set(
    projected
      .filter(generated)
      .map((model) => model.model.trim().toLowerCase()),
  );
  const existingIds = new Set(
    models.filter(generated).map((model) => model.model.trim().toLowerCase()),
  );
  const retained = models.filter(
    (model) =>
      !generated(model) || projectedIds.has(model.model.trim().toLowerCase()),
  );
  const newAliases = projected
    .filter(
      (model) =>
        generated(model) && !existingIds.has(model.model.trim().toLowerCase()),
    )
    // A protocol probe on the base credential does not verify the group key.
    .map(({ protocolCapability: _protocolCapability, ...model }) => model);
  return [...retained, ...newAliases];
}

// 把 /models 返回值合并进 provider modelCatalog；可选择把已有目录当作用户保留列表，只刷新元数据不追加已删除模型。
export function mergeFetchedModelsIntoWizardProvider(
  provider: Provider,
  fetchedModels: FetchedModel[],
  options: MergeFetchedWizardModelsOptions = {},
): Provider {
  const existingModels = readWizardModelCatalog(provider);
  const baseModels = existingModels.filter(
    (model) => !isGeneratedCodexApiKeyGroupModel(model),
  );
  const result = reconcileFetchedCodexCatalogRows(
    baseModels,
    fetchedModels,
    {
      providerId: provider.id,
      providerName: provider.name,
      baseUrl: readWizardProviderBaseUrl(provider),
    },
    {
      // Keep the complete upstream inventory visible. Existing selections stay
      // authoritative because new rows are disabled when a catalog already
      // exists.
      appendNew: true,
      createRow: (seed) => {
        const { enabled, ...model } = seed;
        return (
          enabled === false ? { ...model, enabled: false } : model
        ) as CodexCatalogModel;
      },
      existingMetadataMode:
        options.completeRemoteCatalog === false ? "preserve" : "refresh",
      // Only a complete response from this provider can disable missing rows.
      removeMissingRemote:
        options.completeRemoteCatalog !== false &&
        isCompleteCodexCatalogFetch(
          readCodexApiKeyGroups(provider.settingsConfig),
        ),
      includeUnboundRemoteRows: true,
      markMissingRemoteDisabled: true,
      newRowEnabled: existingModels.length === 0,
      contextWindowFormat: "number",
      inferContextWindow: false,
    },
  );
  // Keep alias-specific options and exclusions. A base-key refresh supplies
  // metadata for the base rows and may discover additional group bindings.
  let baseIndex = 0;
  const models = projectWizardCredentialAliases(provider, [
    ...existingModels.map((model) =>
      isGeneratedCodexApiKeyGroupModel(model)
        ? model
        : result.rows[baseIndex++],
    ),
    ...result.rows.slice(baseIndex),
  ]);
  const catalog = { ...readWizardModelCatalogConfig(provider) };
  const rawSpawnAgentModels =
    catalog.spawnAgentModels ?? catalog.spawn_agent_models;
  if (Array.isArray(rawSpawnAgentModels)) {
    catalog.spawnAgentModels = canonicalizeCodexModelReferences(
      rawSpawnAgentModels,
      buildCodexModelReferenceIndex(models),
      5,
    );
  }
  delete catalog.spawn_agent_models;
  const settingsConfig = { ...provider.settingsConfig };
  delete settingsConfig.model_catalog;
  return {
    ...provider,
    settingsConfig: {
      ...settingsConfig,
      modelCatalog: {
        ...catalog,
        models,
      },
    },
  };
}

// 判断某个模型源是否应该优先保留原始可见模型名；官方/订阅源是重名冲突的 canonical 侧。
function isCanonicalModelSource(provider: Provider): boolean {
  return isOfficialCodexSource(provider);
}

// 收集重名模型冲突，供向导进入“重名确认”状态并展示需要用户理解的别名策略。
export function collectWizardModelNameCollisions(
  providers: Provider[],
): WizardModelNameCollision[] {
  const ownersByUpstream = new Map<string, Provider[]>();
  for (const provider of providers) {
    for (const model of readIncludedWizardModelCatalog(provider)) {
      const identities = modelBindingIdentityValues(model);
      const upstream = identities[0];
      if (!upstream) continue;
      const owners = ownersByUpstream.get(upstream) ?? [];
      owners.push(provider);
      ownersByUpstream.set(upstream, owners);
    }
  }
  return Array.from(ownersByUpstream.entries())
    .filter(([, owners]) => owners.length > 1)
    .map(([upstreamModel, owners]) => ({
      upstreamModel,
      providerIds: owners.map((owner) => owner.id),
      canonicalProviderIds: owners
        .filter(isCanonicalModelSource)
        .map((owner) => owner.id),
    }));
}

// 把 provider 展示名清理成可放进模型 ID 的稳定后缀；优先使用用户能看懂的名称，避免泄露自动生成 ID。
function providerNameSuffix(provider: Provider): string {
  const cleanedName = provider.name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  if (cleanedName) return cleanedName;
  return (
    provider.id
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "") || "provider"
  );
}

// 为非官方重名模型生成稳定别名，保留 upstreamModel 指向真实上游模型名。
function aliasModelName(provider: Provider, modelName: string): string {
  return `${modelName}-${providerNameSuffix(provider)}`;
}

type WizardSourceModelId = (
  provider: Provider,
  model: CodexCatalogModel,
) => string;

const defaultWizardSourceModelId: WizardSourceModelId = (_provider, model) =>
  (isGeneratedCodexApiKeyGroupModel(model)
    ? model.model
    : (model.upstreamModel ?? model.upstream_model ?? model.model)
  ).trim();

// Map draft-visible aliases to the original provider's public row IDs. The
// provider catalog, not a route alias, owns the wire model and credential group.
function buildWizardRouteModelMap(
  provider: Provider,
  sourceModelId: WizardSourceModelId,
  savedAliasRows?: ReadonlySet<CodexCatalogModel>,
): Record<string, string> | undefined {
  const models = readIncludedWizardModelCatalog(provider);
  const entries = models.map((model) => ({
    visible: model.model.trim(),
    canonical: sourceModelId(provider, model),
    saved: savedAliasRows?.has(model),
  }));
  const aliasedTargets = new Set(
    entries
      .filter(({ visible, canonical, saved }) => saved || visible !== canonical)
      .map(({ canonical }) => canonical),
  );
  const aliasEntries = entries
    .filter(
      ({ visible, canonical }) =>
        visible && canonical && aliasedTargets.has(canonical),
    )
    .map(({ visible, canonical }) => [visible, canonical]);
  return aliasEntries.length > 0 ? Object.fromEntries(aliasEntries) : undefined;
}

// 判断模型目录是否主要是 OpenAI 官方 GPT/O 系列；这些模型应优先保持 Responses 原生链路。
function hasOpenAiResponsesNativeModels(provider: Provider): boolean {
  if (!isOfficialCodexSource(provider)) return false;
  return readIncludedWizardModelCatalog(provider).some((model) => {
    const upstream = (
      model.upstreamModel ??
      model.upstream_model ??
      model.model ??
      ""
    )
      .trim()
      .toLowerCase();
    return upstream.startsWith("gpt-") || /^o\d/.test(upstream);
  });
}

// 检测多个 provider 暴露的同名模型；官方保留原名，第三方/中转站自动生成可见别名。
export function resolveWizardModelNameCollisions(
  providers: Provider[],
): Provider[] {
  const collisionKeyFor = (model: CodexCatalogModel): string =>
    isGeneratedCodexApiKeyGroupModel(model)
      ? model.model.trim().toLowerCase()
      : modelBindingIdentityValues(model)[0];
  const ownersByCollisionKey = new Map<string, Provider[]>();
  for (const provider of providers) {
    for (const model of readIncludedWizardModelCatalog(provider)) {
      const collisionKey = collisionKeyFor(model);
      if (!collisionKey) continue;
      const owners = ownersByCollisionKey.get(collisionKey) ?? [];
      if (!owners.some((owner) => owner.id === provider.id)) {
        owners.push(provider);
      }
      ownersByCollisionKey.set(collisionKey, owners);
    }
  }

  const directNames = new Set<string>();
  const reservedNames = new Set<string>();
  const candidates = providers.map((provider) => {
    const models = readWizardModelCatalog(provider);
    const canonicalNames = new Set(
      models.map((model) => model.model.trim().toLowerCase()),
    );
    const rows = models.map((model) => {
      const upstream =
        model.upstreamModel ?? model.upstream_model ?? model.model;
      const generated = isGeneratedCodexApiKeyGroupModel(model);
      const owners = ownersByCollisionKey.get(collisionKeyFor(model)) ?? [];
      const needsAlias =
        model.enabled !== false &&
        owners.length > 1 &&
        (generated || !isCanonicalModelSource(provider));
      const preferred = needsAlias
        ? aliasModelName(provider, generated ? model.model : upstream)
        : model.model;
      if (model.enabled !== false) {
        const key = preferred.trim().toLowerCase();
        reservedNames.add(key);
        if (!needsAlias) directNames.add(key);
      }
      return { model, upstream, preferred, needsAlias };
    });
    return { rows, canonicalNames };
  });

  const usedNames = new Set<string>();
  const nextSuffixByName = new Map<string, number>();
  return providers.map((provider, providerIndex) => {
    const { rows, canonicalNames } = candidates[providerIndex];
    const nextModels = rows.map(
      ({ model, upstream, preferred, needsAlias }) => {
        if (model.enabled === false) return model;
        const key = preferred.trim().toLowerCase();
        let visible = preferred;
        // Provider display names can repeat. Reserve preferred IDs before
        // assigning suffixes, and respect public IDs in the target catalog,
        // including excluded rows that still own their exact identity.
        if (
          usedNames.has(key) ||
          (needsAlias && (directNames.has(key) || canonicalNames.has(key)))
        ) {
          let suffix = nextSuffixByName.get(key) ?? 2;
          let visibleKey: string;
          do {
            visible = `${preferred.trim()}-${suffix++}`;
            visibleKey = visible.toLowerCase();
          } while (
            reservedNames.has(visibleKey) ||
            canonicalNames.has(visibleKey)
          );
          nextSuffixByName.set(key, suffix);
          reservedNames.add(visibleKey);
        }
        usedNames.add(visible.trim().toLowerCase());
        return {
          ...model,
          model: visible,
          ...(visible === model.model
            ? {}
            : { displayName: model.displayName ?? visible }),
          upstreamModel: upstream,
        };
      },
    );
    return {
      ...provider,
      settingsConfig: {
        ...provider.settingsConfig,
        modelCatalog: {
          ...(readWizardModelCatalogConfig(provider) ?? {}),
          models: nextModels,
        },
      },
    };
  });
}

export function resolveWizardSourceModelContext(
  sourceProviders: Provider[],
  existingRoutes: CodexRoutingRouteV2[] = [],
): {
  sources: Provider[];
  sourceModelId: WizardSourceModelId;
  sourceCatalogByProviderId: Map<string, CodexCatalogModel[]>;
  savedAliasRows: ReadonlySet<CodexCatalogModel>;
} {
  const routeIndexByProvider = new Map<string, number>();
  existingRoutes.forEach((route, index) => {
    if (!routeIndexByProvider.has(route.targetProviderId)) {
      routeIndexByProvider.set(route.targetProviderId, index);
    }
  });
  // Older plans can contain overlapping custom aliases. Keep the existing
  // route's precedence even if the provider list arrives in a different order.
  const orderedSources = [...sourceProviders].sort(
    (left, right) =>
      (routeIndexByProvider.get(left.id) ?? existingRoutes.length) -
      (routeIndexByProvider.get(right.id) ?? existingRoutes.length),
  );
  const sources = resolveWizardModelNameCollisions(orderedSources);
  // Collision resolution changes draft picker names only. Keep the original
  // provider row ID as the persisted selection/alias target, never its shared
  // upstream wire name. This map is transient and cannot become another source
  // of persisted catalog truth. Reuse it when restoring saved draft choices.
  const sourceIdByResolvedModel = new Map<CodexCatalogModel, string>();
  const sourceCatalogByProviderId = new Map(
    sourceProviders.map((provider) => [
      provider.id,
      readWizardModelCatalog(provider),
    ]),
  );
  const normalize = (name: string) => name.trim().toLowerCase();
  const canonicalCounts = new Map<string, number>();
  for (const catalog of sourceCatalogByProviderId.values()) {
    for (const { model, enabled } of catalog) {
      if (enabled === false) continue;
      const key = normalize(model);
      canonicalCounts.set(key, (canonicalCounts.get(key) ?? 0) + 1);
    }
  }
  const candidates = sources.map((provider) => {
    const originals = sourceCatalogByProviderId.get(provider.id)!;
    const publicIds = new Set(originals.map((row) => normalize(row.model)));
    const aliases = new Map<string, string[]>();
    const routeIndex = routeIndexByProvider.get(provider.id);
    const saved =
      routeIndex === undefined ? undefined : existingRoutes[routeIndex].aliases;
    if (saved && Object.keys(saved).length > 0) {
      // Use public and wire identities here. Metadata left behind by a
      // deleted or renamed row cannot keep its old route alias alive.
      const sourceIndex = buildCodexModelReferenceIndex(
        originals.map((row) => ({
          model: row.model,
          upstreamModel: row.upstreamModel ?? row.upstream_model,
          enabled: row.enabled,
          apiKeyGroupGenerated: isGeneratedCodexApiKeyGroupModel(row),
        })),
      );
      for (const alias of Object.keys(saved).sort()) {
        const visible = alias.trim();
        const reference = saved[alias];
        if (!visible || typeof reference !== "string") continue;
        const exactVisible = publicIds.has(normalize(visible))
          ? sourceIndex.resolve(visible)
          : undefined;
        // Older routes could save a public group alias pointing to its wire
        // name. A canonical target in newer routes identifies the exact row.
        const legacyOwner =
          exactVisible &&
          normalize(sourceIndex.upstreamFor(exactVisible) ?? "") ===
            normalize(reference)
            ? exactVisible
            : undefined;
        const target = legacyOwner ?? sourceIndex.resolve(reference);
        if (!target) continue;
        const names = aliases.get(target) ?? [];
        names.push(visible);
        aliases.set(target, names);
      }
    }
    const rows = readWizardModelCatalog(provider).map((model, index) => {
      const original = originals[index];
      const canonical = original.model.trim();
      return {
        model,
        original,
        canonical,
        savedNames: aliases.get(canonical) ?? [],
      };
    });
    return { provider, rows, publicIds };
  });

  const usedNames = new Set<string>();
  const allocate = (
    name: string,
    canonical: string,
    provider: Provider,
    publicIds: Set<string>,
  ) => {
    const available = (candidate: string) => {
      const key = normalize(candidate);
      return (
        !usedNames.has(key) &&
        (key === normalize(canonical) || !publicIds.has(key))
      );
    };
    let visible = name;
    if (!available(visible)) {
      const base = aliasModelName(provider, name);
      visible = base;
      for (let suffix = 2; !available(visible); suffix += 1) {
        visible = `${base}-${suffix}`;
      }
    }
    usedNames.add(normalize(visible));
    return visible;
  };
  const projectedAliases = new Map<CodexCatalogModel, string[]>();
  for (const { provider, rows, publicIds } of candidates) {
    for (const { model, canonical, savedNames } of rows) {
      if (model.enabled !== false && savedNames.length > 0) {
        projectedAliases.set(
          model,
          savedNames.map((name) => {
            const key = normalize(name);
            // Existing selections of this name belong to the old alias. Give
            // the new exact row its own visible name as well.
            if (key !== normalize(canonical) && publicIds.has(key)) {
              usedNames.add(key);
            }
            return allocate(name, canonical, provider, publicIds);
          }),
        );
      }
    }
  }
  const savedAliasRows = new Set<CodexCatalogModel>();
  const projectedSources = candidates.map(({ provider, rows, publicIds }) => {
    const models = rows.flatMap(({ model, original, canonical }) => {
      const names =
        model.enabled === false
          ? [model.model]
          : (projectedAliases.get(model) ?? [
              allocate(model.model, canonical, provider, publicIds),
            ]);
      return names.map((visible) => {
        const projected =
          visible === model.model
            ? model
            : {
                ...model,
                model: visible,
                displayName: original.displayName ?? visible,
              };
        sourceIdByResolvedModel.set(projected, canonical);
        if (
          projectedAliases.has(model) &&
          (canonicalCounts.get(normalize(canonical)) ?? 0) > 1
        ) {
          savedAliasRows.add(projected);
        }
        return projected;
      });
    });
    return {
      ...provider,
      settingsConfig: {
        ...provider.settingsConfig,
        modelCatalog: { ...readWizardModelCatalogConfig(provider), models },
      },
    };
  });
  const sourceModelId: WizardSourceModelId = (provider, model) =>
    sourceIdByResolvedModel.get(model) ??
    defaultWizardSourceModelId(provider, model);
  return {
    sources: projectedSources,
    sourceModelId,
    sourceCatalogByProviderId,
    savedAliasRows,
  };
}

// 按 provider 名称和模型名推断默认前缀；这些前缀只作为向导初始规则，后续可在工作台细调。
export function inferWizardRoutePrefixes(provider: Provider): string[] {
  const text = `${provider.id} ${provider.name} ${provider.category ?? ""} ${
    provider.meta?.providerType ?? ""
  }`.toLowerCase();
  const models = readIncludedWizardModelCatalog(provider).map((model) =>
    model.model.toLowerCase(),
  );
  const has = (value: string) =>
    text.includes(value) || models.some((model) => model.startsWith(value));
  const prefixes = new Set<string>();
  if (has("openai") || has("gpt")) prefixes.add("gpt");
  if (has("openai") || models.some((model) => /^o\d/.test(model))) {
    prefixes.add("o");
  }
  if (has("deepseek")) prefixes.add("deepseek");
  if (has("qwen")) prefixes.add("qwen");
  if (has("ollama") || has("vllm") || has("local")) prefixes.add("local");
  return Array.from(prefixes);
}

// 推断 route 上游协议；官方 GPT/O 模型优先走 Responses，未知第三方默认走 Chat Completions。
export function inferWizardApiFormat(provider: Provider): CodexApiFormat {
  const config = provider.settingsConfig ?? {};
  if (hasOpenAiResponsesNativeModels(provider)) {
    return "openai_responses";
  }
  return (
    provider.meta?.apiFormat ??
    config.apiFormat ??
    config.api_format ??
    "openai_chat"
  );
}

// 推断 provider 的缓存能力；这里只生成安全默认，不会让自动缓存平台收到 OpenAI 私有参数。
export function inferWizardCacheConfig(provider: Provider): CodexCacheConfig {
  const text = `${provider.id} ${provider.name} ${provider.category ?? ""} ${
    provider.meta?.providerType ?? ""
  }`.toLowerCase();
  const models = readIncludedWizardModelCatalog(provider).map((model) =>
    String(model.upstreamModel ?? model.upstream_model ?? model.model)
      .trim()
      .toLowerCase(),
  );
  const hasModel = (needle: string) =>
    models.some((model) => model.includes(needle));
  if (
    isOfficialCodexSource(provider) ||
    hasOpenAiResponsesNativeModels(provider)
  ) {
    return {
      cacheMode: "openai_prompt_cache",
      supportsPromptCacheKey: true,
      supportsPromptCacheRetention: true,
      promptCacheKey: provider.meta?.promptCacheKey,
      promptCacheRetention: provider.meta?.promptCacheRetention,
      usageFields: [
        "usage.input_tokens_details.cached_tokens",
        "usage.prompt_tokens_details.cached_tokens",
      ],
    };
  }
  if (text.includes("deepseek") || hasModel("deepseek")) {
    return {
      cacheMode: "deepseek_context_cache",
      usageFields: [
        "usage.prompt_cache_hit_tokens",
        "usage.prompt_cache_miss_tokens",
      ],
    };
  }
  if (
    text.includes("z.ai") ||
    text.includes("zai") ||
    text.includes("glm") ||
    hasModel("glm")
  ) {
    return {
      cacheMode: "glm_context_cache",
      usageFields: ["usage.prompt_tokens_details.cached_tokens"],
    };
  }
  if (text.includes("dashscope") || text.includes("qwen") || hasModel("qwen")) {
    return {
      cacheMode: "qwen_context_cache",
      usageFields: [
        "usage.input_tokens_details.cached_tokens",
        "usage.prompt_tokens_details.cached_tokens",
        "usage.prompt_tokens_details.cache_creation_input_tokens",
      ],
    };
  }
  return { cacheMode: "unknown" };
}

// 每个 provider 默认探测其 modelCatalog 暴露的全部可见模型；这是用户显式点击的真实请求，不在向导自动执行。
export function getWizardConnectivityProbeModels(provider: Provider): string[] {
  return Array.from(
    new Set(
      readIncludedWizardModelCatalog(provider)
        .map((model) => model.model?.trim())
        .filter((model): model is string => Boolean(model)),
    ),
  );
}

// 将真实 `/v1/responses` 探测结果归类为“可继续/阻塞”；Chat-only provider 的 Responses 失败不是阻塞。
export function classifyWizardConnectivityResult(args: {
  provider: Provider;
  model: string;
  ok: boolean;
  detail: string;
  url?: string;
  httpStatus?: number | null;
}): WizardConnectivityResult {
  const apiFormat = inferWizardApiFormat(args.provider);
  if (args.ok) {
    return {
      providerId: args.provider.id,
      providerName: args.provider.name,
      model: args.model,
      status: "pass",
      canContinue: true,
      detail: i18n.t("codexWizardResult.responsesPassed", {
        defaultValue: "Direct /v1/responses probe passed.",
      }),
      url: args.url,
      httpStatus: args.httpStatus,
    };
  }

  const chatOnlyCanContinue = apiFormat === "openai_chat";
  return {
    providerId: args.provider.id,
    providerName: args.provider.name,
    model: args.model,
    status: chatOnlyCanContinue ? "warn" : "fail",
    canContinue: chatOnlyCanContinue,
    detail: chatOnlyCanContinue
      ? i18n.t("codexWizardResult.chatFallback", {
          defaultValue:
            "Direct /v1/responses failed, but this provider uses Chat Completions. MultiRouter converts requests to /chat/completions at runtime. Upstream: {{detail}}",
          detail: args.detail,
        })
      : i18n.t("codexWizardResult.responsesBlocked", {
          defaultValue:
            "This provider uses direct Responses. A /v1/responses failure blocks real Codex requests. Upstream: {{detail}}",
          detail: args.detail,
        }),
    url: args.url,
    httpStatus: args.httpStatus,
  };
}

// 结合 Responses 与 Chat 两条真实探测结果，判断 provider 应该用哪个上游协议。
export function classifyWizardDualProtocolConnectivityResult(args: {
  provider: Provider;
  model: string;
  responses: WizardProtocolProbe;
  chat: WizardProtocolProbe;
}): WizardConnectivityResult {
  const base = {
    providerId: args.provider.id,
    providerName: args.provider.name,
    model: args.model,
    url: args.responses.url ?? args.chat.url,
    httpStatus: args.responses.httpStatus ?? args.chat.httpStatus,
  };
  if (args.responses.ok && args.chat.ok) {
    return {
      ...base,
      status: "pass",
      canContinue: true,
      recommendedApiFormat: "openai_responses",
      detail: i18n.t("codexWizardResult.bothPassed", {
        defaultValue:
          "Basic Responses and Chat Completions requests work. This only verifies protocol entry points, authentication, and model names; native Codex tools still prefer Responses.",
      }),
    };
  }
  if (args.responses.ok) {
    return {
      ...base,
      status: "pass",
      canContinue: true,
      recommendedApiFormat: "openai_responses",
      detail: i18n.t("codexWizardResult.responsesOnly", {
        defaultValue:
          "Basic Responses requests work; Chat Completions failed. Responses will be used. This is not full Codex feature verification. Chat: {{detail}}",
        detail: args.chat.detail,
      }),
    };
  }
  if (args.chat.ok) {
    return {
      ...base,
      status: "warn",
      canContinue: true,
      recommendedApiFormat: "openai_chat",
      detail: i18n.t("codexWizardResult.chatOnly", {
        defaultValue:
          "Responses failed but Chat Completions works. Keep the Chat conversion path. Responses: {{detail}}",
        detail: args.responses.detail,
      }),
    };
  }
  return {
    ...base,
    status: "fail",
    canContinue: false,
    detail: i18n.t("codexWizardResult.bothFailed", {
      defaultValue:
        "Both Responses and Chat Completions failed. Check API keys, Base URLs, model permissions, quota, network, or upstream availability. Responses: {{responses}}; Chat: {{chat}}",
      responses: args.responses.detail,
      chat: args.chat.detail,
    }),
  };
}

// 没有可探测配置时生成跳过结果；有模型目录则可继续但有风险，没有目录则阻塞。
export function skippedWizardConnectivityResult(
  provider: Provider,
  reason: string,
): WizardConnectivityResult {
  const hasCatalog = hasWizardModelCatalog(provider);
  return {
    providerId: provider.id,
    providerName: provider.name,
    model: "*",
    status: hasCatalog ? "skipped" : "fail",
    canContinue: hasCatalog,
    detail: hasCatalog
      ? i18n.t("codexWizardResult.skippedCatalog", {
          defaultValue:
            "{{reason}}; modelCatalog exists, so you may continue without a verified real response.",
          reason,
        })
      : i18n.t("codexWizardResult.skippedEmpty", {
          defaultValue:
            "{{reason}}; no modelCatalog exists, so route availability cannot be confirmed.",
          reason,
        }),
  };
}

// 聚合连通性结果：只要存在阻塞项，状态机就不应自动进入保存发布。
export function canContinueAfterConnectivity(
  results: WizardConnectivityResult[],
): boolean {
  return results.length > 0 && results.every((result) => result.canContinue);
}

// 将 Chat / Responses 双协议探测结果反写到向导草稿；用户手动锁定的协议优先于探测推荐。
export function applyWizardConnectivityApiFormatOverrides(
  providers: Provider[],
  results: WizardConnectivityResult[],
): Provider[] {
  if (results.length === 0) return providers;
  const resultsByProvider = new Map<string, WizardConnectivityResult[]>();
  for (const result of results) {
    const bucket = resultsByProvider.get(result.providerId) ?? [];
    bucket.push(result);
    resultsByProvider.set(result.providerId, bucket);
  }

  return providers.map((provider) => {
    const providerResults = resultsByProvider.get(provider.id) ?? [];
    if (provider.meta?.apiFormatSource === "manual") {
      return provider;
    }
    const formatByCanonicalModel = new Map<string, CodexApiFormat>();
    for (const result of providerResults) {
      if (result.status === "fail" || result.status === "skipped") continue;
      const format =
        result.recommendedApiFormat ??
        (result.status === "pass" ? "openai_responses" : undefined);
      if (format) formatByCanonicalModel.set(result.model, format);
    }
    if (formatByCanonicalModel.size === 0) return provider;
    const models = readWizardModelCatalog(provider).map((model) => {
      const canonicalModel =
        model.upstreamModel ?? model.upstream_model ?? model.model;
      const apiFormat =
        formatByCanonicalModel.get(canonicalModel) ??
        formatByCanonicalModel.get(model.model);
      return apiFormat ? { ...model, apiFormat } : model;
    });
    return {
      ...provider,
      settingsConfig: {
        ...(provider.settingsConfig ?? {}),
        modelCatalog: {
          ...(readWizardModelCatalogConfig(provider) ?? {}),
          models,
        },
      },
    };
  });
}

// 按用户最终保留的模型顺序过滤每个 provider 的目录；路由和最终 catalog 必须共享这份过滤结果。
export function filterWizardProvidersByModelOrder(
  providers: Provider[],
  modelOrder?: string[],
): Provider[] {
  const enabledModels = new Set(
    (modelOrder ?? []).map((model) => model.trim()).filter(Boolean),
  );
  const orderIndex = new Map(
    (modelOrder ?? []).map((model, index) => [model, index]),
  );
  return providers
    .map((provider) => {
      const models = readIncludedWizardModelCatalog(provider)
        .filter((model) => !modelOrder || enabledModels.has(model.model))
        .sort(
          (left, right) =>
            (orderIndex.get(left.model) ?? Number.MAX_SAFE_INTEGER) -
            (orderIndex.get(right.model) ?? Number.MAX_SAFE_INTEGER),
        );
      return {
        ...provider,
        settingsConfig: {
          ...provider.settingsConfig,
          modelCatalog: {
            ...(readWizardModelCatalogConfig(provider) ?? {}),
            models,
          },
        },
      };
    })
    .filter((provider) => readWizardModelCatalog(provider).length > 0);
}

function canonicalWizardModelIds(
  provider: Provider,
  sourceModelId: WizardSourceModelId = defaultWizardSourceModelId,
): string[] {
  return Array.from(
    new Set(
      readIncludedWizardModelCatalog(provider)
        .map((model) => sourceModelId(provider, model))
        .filter(Boolean),
    ),
  );
}

export interface WizardRouteAliasSelectionIssue {
  routeId: string;
  routeLabel?: string;
  providerName?: string;
  alias: string;
  canonicalModel: string;
  reason: string;
}

export function wizardRouteDisplayLabel(
  route: Pick<CodexRoutingRouteV2, "id" | "label">,
  providerName?: string | null,
): string {
  const label = route.label?.trim();
  const routeId = route.id.trim();
  if (label && label.toLowerCase() !== routeId.toLowerCase()) {
    return label;
  }
  return providerName?.trim() || label || routeId;
}

export function collectWizardRouteAliasSelectionIssues(
  routes: Array<
    Pick<
      CodexRoutingRouteV2,
      "id" | "label" | "targetProviderId" | "modelSelection" | "aliases"
    >
  >,
  providers: Provider[],
): WizardRouteAliasSelectionIssue[] {
  const providersById = new Map(
    providers.map((provider) => [provider.id, provider]),
  );
  const issues: WizardRouteAliasSelectionIssue[] = [];
  for (const route of routes) {
    const provider = providersById.get(route.targetProviderId);
    if (!provider) continue;
    const routeLabel = wizardRouteDisplayLabel(route, provider.name);
    const sourceIndex = buildCodexModelReferenceIndex(
      readWizardModelCatalog(provider),
    );
    const selectedSet =
      route.modelSelection?.mode === "all"
        ? null
        : new Set(
            (route.modelSelection?.models ?? [])
              .map((model) =>
                resolveCodexRouteModelReference(
                  model,
                  sourceIndex,
                  route.aliases,
                ),
              )
              .filter((model): model is string => Boolean(model)),
          );
    for (const [alias, target] of Object.entries(route.aliases ?? {})) {
      const canonicalModel = target.trim();
      if (!canonicalModel) continue;
      const canonical = sourceIndex.resolve(canonicalModel);
      if (!canonical) {
        issues.push({
          routeId: route.id,
          routeLabel,
          providerName: provider.name,
          alias,
          canonicalModel,
          reason: i18n.t("codexWizardResult.aliasRemoved", {
            defaultValue:
              "The alias target was removed or renamed in the provider model catalog.",
          }),
        });
      } else if (selectedSet && !selectedSet.has(canonical)) {
        issues.push({
          routeId: route.id,
          routeLabel,
          providerName: provider.name,
          alias,
          canonicalModel,
          reason: i18n.t("codexWizardResult.aliasUnselected", {
            defaultValue:
              "The alias target is not in this route's canonical selection.",
          }),
        });
      }
    }
  }
  return issues;
}

// 为模型源生成 provider 分组 route；只引用 targetProviderId，不复制第三方 bearer 密钥。
export function buildWizardRoutesFromSources(
  providers: Provider[],
  existingRoutes: CodexRoutingRouteV2[] = [],
  sourceModelId: WizardSourceModelId = defaultWizardSourceModelId,
  savedAliasRows?: ReadonlySet<CodexCatalogModel>,
): CodexRoutingRouteV2[] {
  return providers.filter(hasWizardModelCatalog).map((provider) => {
    const modelMap = buildWizardRouteModelMap(
      provider,
      sourceModelId,
      savedAliasRows,
    );
    const existingRoute = existingRoutes.find(
      (route) => route.targetProviderId === provider.id,
    );
    const canonicalModels = new Set(
      canonicalWizardModelIds(provider, sourceModelId),
    );
    const sourceModels = readWizardModelCatalog(provider);
    // Current public IDs own references before any visible/wire projection.
    // This boundary intentionally accepts public and wire IDs only: historical
    // metadata aliases cannot carry a saved route name into a renamed row.
    const sourceIndex = buildCodexModelReferenceIndex(
      sourceModels.map((model) => ({
        model: model.model,
        upstreamModel: model.upstreamModel ?? model.upstream_model,
        enabled: model.enabled,
        ...(isGeneratedCodexApiKeyGroupModel(model)
          ? { apiKeyGroupGenerated: true }
          : {}),
      })),
    );
    const sourceIdByCanonical = new Map(
      sourceModels.map((model) => {
        const projected = sourceModelId(provider, model);
        return [model.model.trim(), projected];
      }),
    );
    const aliases = { ...(modelMap ?? {}) };
    // A generated collision alias becomes part of the route contract on first
    // save. Keep that persisted spelling when the Provider is renamed later.
    for (const [visible, canonical] of Object.entries(
      existingRoute?.aliases ?? {},
    )) {
      const resolved = sourceIndex.resolve(canonical);
      const target = resolved ? sourceIdByCanonical.get(resolved) : undefined;
      if (!target || !canonicalModels.has(target)) continue;
      for (const [generatedVisible, generatedTarget] of Object.entries(
        aliases,
      )) {
        if (generatedTarget === target) delete aliases[generatedVisible];
      }
      aliases[visible] = target;
    }
    return {
      id: `router-${provider.id}`,
      label: provider.name,
      enabled: true,
      targetProviderId: provider.id,
      modelSelection: { mode: "all" },
      matchPrefixes: inferWizardRoutePrefixes(provider),
      aliases: Object.fromEntries(
        Object.entries(aliases).filter(([, canonical]) =>
          canonicalModels.has(canonical.trim()),
        ),
      ),
      ...(provider.id === "codex-official" && provider.category === "official"
        ? {}
        : { authPolicy: { source: "provider_config" as const } }),
    };
  });
}

// 从已处理重名的模型源生成 MultiRouter catalog；保留 upstreamModel 供运行时把别名映射回真实模型。
export function buildWizardModelCatalog(
  providers: Provider[],
  options: Pick<
    WizardPlanBuildOptions,
    "catalogModelOrder" | "spawnAgentModels"
  > & { includeDisabled?: boolean } = {},
): CodexModelCatalogConfig {
  const byModel = new Map<string, CodexCatalogModel>();
  for (const provider of providers) {
    const sourceModels = options.includeDisabled
      ? readWizardModelCatalog(provider)
      : readIncludedWizardModelCatalog(provider);
    for (const model of sourceModels) {
      const key = model.model.trim().toLowerCase();
      const current = byModel.get(key);
      if (!current || (current.enabled === false && model.enabled !== false)) {
        byModel.set(key, model);
      }
    }
  }
  const baseModels = Array.from(byModel.values());
  const models = options.catalogModelOrder
    ? options.catalogModelOrder
        .map((model) => byModel.get(model.trim().toLowerCase()))
        .filter((model): model is CodexCatalogModel => Boolean(model))
    : baseModels;
  const modelSet = new Set(models.map((model) => model.model));
  const spawnAgentModels = (options.spawnAgentModels ?? [])
    .map((model) => model.trim())
    .filter((model) => modelSet.has(model))
    .slice(0, 5);
  return {
    models,
    spawnAgentModels:
      spawnAgentModels.length > 0
        ? spawnAgentModels
        : models.map((model) => model.model).slice(0, 5),
  };
}

// 生成官方 OAuth 源的去重键；未绑定账号时都代表后端默认 ChatGPT 账号。
function wizardCodexOAuthDedupKey(provider: Provider): string {
  return `codex-oauth:${readWizardCodexOAuthAccountId(provider) ?? "default"}`;
}

// 为等价官方 OAuth 源打分；优先保留已有真实目录，其次保留稳定官方 seed。
function wizardCodexOAuthSourceScore(provider: Provider): number {
  let score = readWizardModelCatalog(provider).length * 1000;
  if (provider.id === "codex-official") score += 100;
  if (provider.category === "official") score += 50;
  if (readWizardCodexOAuthAccountId(provider)) score += 10;
  return score;
}

// 收敛等价官方 OAuth 源，避免 `default` 和 `codex-official` 对同一默认账号重复取模和重复报错。
function dedupeWizardCodexOAuthSources(providers: Provider[]): Provider[] {
  const result: Provider[] = [];
  const selectedByKey = new Map<string, Provider>();
  const indexByKey = new Map<string, number>();

  for (const provider of providers) {
    if (!isWizardCodexOAuthSource(provider)) {
      result.push(provider);
      continue;
    }

    const key = wizardCodexOAuthDedupKey(provider);
    const current = selectedByKey.get(key);
    if (!current) {
      selectedByKey.set(key, provider);
      indexByKey.set(key, result.length);
      result.push(provider);
      continue;
    }

    if (
      wizardCodexOAuthSourceScore(provider) <=
      wizardCodexOAuthSourceScore(current)
    ) {
      continue;
    }

    const index = indexByKey.get(key);
    if (index !== undefined) {
      result[index] = provider;
      selectedByKey.set(key, provider);
    }
  }

  return result;
}

// 过滤出向导默认可用的普通 Codex provider；空目录 provider 仍保留，便于引导用户先刷新模型。
export function defaultWizardModelSources(providers: Provider[]): Provider[] {
  return dedupeWizardCodexOAuthSources(
    providers.filter((provider) => !isCodexMultiRouterPlan(provider)),
  );
}

export function initialWizardSelectedSourceIds(
  existingPlan: Provider | null | undefined,
  sourceProviders: Provider[],
): string[] {
  const availableIds = sourceProviders.map((provider) => provider.id);
  const routing = existingPlan?.settingsConfig?.codexRouting as
    CodexRoutingConfigV2 | undefined;
  if (routing?.schemaVersion !== 2) return availableIds;

  const routedProviderIds = new Set(
    (routing.routes ?? []).map((route) => route.targetProviderId),
  );
  return availableIds.filter((providerId) => routedProviderIds.has(providerId));
}

export function readWizardPlanRoutes(
  plan: Provider | null | undefined,
): CodexRoutingRouteV2[] {
  const routing = plan?.settingsConfig?.codexRouting;
  return routing?.schemaVersion === 2 ? (routing.routes ?? []) : [];
}

export function initialWizardSpawnAgentModels(
  existingPlan: Provider | null | undefined,
): string[] {
  const routing = existingPlan?.settingsConfig?.codexRouting;
  const catalog = readWizardModelCatalogConfig(existingPlan);
  const requested =
    routing?.schemaVersion === 2
      ? routing.spawnAgentModels
      : (catalog?.spawnAgentModels ?? catalog?.spawn_agent_models);
  return Array.isArray(requested)
    ? requested.filter((model): model is string => typeof model === "string")
    : [];
}

export function initialWizardCatalogModelOrder(
  existingPlan: Provider | null | undefined,
  sourceProviders: Provider[],
): string[] | null {
  const routing = existingPlan?.settingsConfig?.codexRouting as
    CodexRoutingConfigV2 | undefined;
  if (routing?.schemaVersion !== 2) {
    return readWizardModelCatalogConfig(existingPlan)
      ? existingPlan
        ? readIncludedWizardModelCatalog(existingPlan).map(
            (model) => model.model,
          )
        : []
      : null;
  }

  const enabledRoutes = (routing.routes ?? []).filter(
    (route) => route.enabled !== false,
  );
  if (
    enabledRoutes.length > 0 &&
    enabledRoutes.every((route) => route.modelSelection?.mode !== "include")
  ) {
    return null;
  }

  // Use the same source scope as the active draft. An unselected source must
  // not rename restored choices into aliases absent from the draft catalog.
  const selectedSourceIds = new Set(
    initialWizardSelectedSourceIds(existingPlan, sourceProviders),
  );
  const selectedSources = sourceProviders.filter((source) =>
    selectedSourceIds.has(source.id),
  );
  const { sources, sourceModelId, sourceCatalogByProviderId } =
    resolveWizardSourceModelContext(selectedSources, routing.routes ?? []);
  const sourceById = new Map(
    sources.map((provider) => [provider.id, provider]),
  );
  const ordered: string[] = [];
  for (const route of routing.routes ?? []) {
    if (route.enabled === false) continue;
    const source = sourceById.get(route.targetProviderId);
    if (!source) continue;
    const sourceIndex = buildCodexModelReferenceIndex(
      sourceCatalogByProviderId.get(source.id) ?? [],
    );
    const selected =
      route.modelSelection?.mode === "include"
        ? new Set(
            route.modelSelection.models
              .map((model) =>
                resolveCodexRouteModelReference(
                  model,
                  sourceIndex,
                  route.aliases,
                ),
              )
              .filter((model): model is string => Boolean(model)),
          )
        : null;
    for (const model of readIncludedWizardModelCatalog(source)) {
      if (selected && !selected.has(sourceModelId(source, model))) continue;
      if (!ordered.includes(model.model)) ordered.push(model.model);
    }
  }
  return ordered;
}

// 向导重建路由/目录后，为既有 subagentV2 生成“旧可见名 → 新可见名”的重定向器。
//
// A visible model name is only unique inside its route/provider scope.  Mapping
// every historical alias through one global upstream map is unsafe: two
// providers may intentionally expose the same wire model while carrying
// different credentials, capabilities, and Sub-Agent roles.  Keep aliases
// provider-scoped, preserve an alias that is still present, and fail closed
// when the owning source or model is gone.
function buildSubagentNameRedirector(
  oldRoutes: CodexRoutingRouteV2[],
  newRoutes: CodexRoutingRouteV2[],
  resolvedSources: Provider[],
  sourceModelId: WizardSourceModelId,
) {
  type RouteScope = {
    providerId: string;
    oldAliasToCanonical: Map<string, string | null>;
    newCanonicalToVisible: Map<string, string | null>;
    newVisibleByKey: Map<string, string>;
  };

  const scopesByProvider = new Map<string, RouteScope>();
  const scopeFor = (providerId: string): RouteScope => {
    const existing = scopesByProvider.get(providerId);
    if (existing) return existing;
    const scope: RouteScope = {
      providerId,
      oldAliasToCanonical: new Map(),
      newCanonicalToVisible: new Map(),
      newVisibleByKey: new Map(),
    };
    scopesByProvider.set(providerId, scope);
    return scope;
  };
  const normalized = (value: string): string => value.trim().toLowerCase();
  const addCanonicalVisible = (
    scope: RouteScope,
    canonical: string,
    visible: string,
  ): void => {
    const canonicalKey = normalized(canonical);
    const visibleKey = normalized(visible);
    if (!canonicalKey || !visibleKey) return;
    scope.newVisibleByKey.set(visibleKey, visible);
    const previous = scope.newCanonicalToVisible.get(canonicalKey);
    if (previous === undefined) {
      scope.newCanonicalToVisible.set(canonicalKey, visible);
    } else if (previous !== visible) {
      // Ambiguous aliases fail closed instead of selecting the first owner.
      scope.newCanonicalToVisible.set(canonicalKey, null);
    }
  };

  for (const route of oldRoutes) {
    if (!route.targetProviderId) continue;
    const scope = scopeFor(route.targetProviderId);
    for (const [visible, canonical] of Object.entries(route.aliases ?? {})) {
      const visibleKey = normalized(visible);
      const canonicalValue = canonical.trim();
      if (visibleKey && canonicalValue) {
        const previous = scope.oldAliasToCanonical.get(visibleKey);
        if (previous === undefined) {
          scope.oldAliasToCanonical.set(visibleKey, canonicalValue);
        } else if (previous !== canonicalValue) {
          // Conflicting historical aliases are not evidence for either target.
          scope.oldAliasToCanonical.set(visibleKey, null);
        }
      }
    }
  }

  // Route aliases replace source-visible names, not augment them. Build the
  // exact selected projection so a regenerated draft alias cannot remain a
  // candidate after a persisted spelling has taken its place.
  for (const route of newRoutes) {
    if (!route.targetProviderId || route.enabled === false) continue;
    const source = resolvedSources.find(
      (provider) => provider.id === route.targetProviderId,
    );
    if (!source) continue;
    const scope = scopeFor(source.id);
    const selected =
      route.modelSelection.mode === "include"
        ? new Set(route.modelSelection.models.map(normalized))
        : null;
    for (const model of readIncludedWizardModelCatalog(source)) {
      const canonical = sourceModelId(source, model);
      if (selected && !selected.has(normalized(canonical))) continue;
      const wire = (
        model.upstreamModel ??
        model.upstream_model ??
        canonical
      ).trim();
      const visibleAliases = Object.entries(route.aliases ?? {})
        .filter(([, target]) => normalized(target) === normalized(canonical))
        .map(([visible]) => visible.trim())
        .filter(Boolean);
      const visibleNames = visibleAliases.length ? visibleAliases : [canonical];
      for (const visible of visibleNames) {
        addCanonicalVisible(scope, canonical, visible);
        // Historical ordinary routes may have stored their unambiguous wire
        // target. Shared-wire siblings deliberately make that redirect closed.
        if (normalized(wire) !== normalized(canonical)) {
          addCanonicalVisible(scope, wire, visible);
        }
      }
    }
  }

  const currentVisibleByKey = new Map<string, string>();
  const ambiguousVisibleKeys = new Set<string>();
  for (const scope of scopesByProvider.values()) {
    for (const [key, visible] of scope.newVisibleByKey) {
      const previous = currentVisibleByKey.get(key);
      // A collision-resolved catalog should not have duplicate visible names,
      // but preserve the fail-closed behavior if a stale draft does.
      if (previous && previous !== visible) {
        currentVisibleByKey.delete(key);
        ambiguousVisibleKeys.add(key);
      } else if (
        !currentVisibleByKey.has(key) &&
        !ambiguousVisibleKeys.has(key)
      ) {
        currentVisibleByKey.set(key, visible);
      }
    }
  }
  function isCurrentVisibleName(value: string): boolean {
    const key = normalized(value);
    return Boolean(
      key && currentVisibleByKey.has(key) && !ambiguousVisibleKeys.has(key),
    );
  }

  function redirectVisibleName(oldVisible: string): string | null {
    const trimmed = oldVisible.trim();
    const oldKey = normalized(trimmed);
    if (!oldKey) return null;

    // Exact materialized public IDs and aliases outrank another source's wire
    // identity. A bare wire that has no current visible row is absent from this
    // map and still cannot steal a profile from its owning route.
    const stable = currentVisibleByKey.get(oldKey);
    if (stable && isCurrentVisibleName(trimmed)) return stable;

    const owners: Array<{ scope: RouteScope; canonical: string }> = [];
    for (const scope of scopesByProvider.values()) {
      const canonical = scope.oldAliasToCanonical.get(oldKey);
      if (canonical) owners.push({ scope, canonical });
    }
    if (owners.length !== 1) return null;

    const { scope, canonical } = owners[0];
    const next = scope.newCanonicalToVisible.get(normalized(canonical));
    return next ?? null;
  }

  function remapSubagentV2(
    current: CodexRoutingConfigV2["subagentV2"],
  ): CodexRoutingConfigV2["subagentV2"] {
    if (!current?.profiles) return current;
    const profiles = current.profiles;
    const next: Record<string, CodexSubagentV2Profile> = {};
    for (const [oldKey, profile] of Object.entries(profiles)) {
      const oldVisible = (
        typeof profile.model === "string" && profile.model.trim()
          ? profile.model
          : oldKey
      ).trim();
      const newVisible = redirectVisibleName(oldVisible);
      if (
        !newVisible ||
        newVisible.toLowerCase() === oldVisible.toLowerCase()
      ) {
        next[oldKey] = profile;
        continue;
      }

      const occupiedByOther =
        Object.prototype.hasOwnProperty.call(next, newVisible) ||
        Object.entries(profiles).some(([otherKey, otherProfile]) => {
          if (otherKey === oldKey) return false;
          const otherVisible = (
            typeof otherProfile.model === "string" && otherProfile.model.trim()
              ? otherProfile.model
              : otherKey
          ).trim();
          return otherVisible.toLowerCase() === newVisible.toLowerCase();
        });
      if (occupiedByOther) {
        next[oldKey] = profile;
        continue;
      }
      next[newVisible] = { ...profile, model: newVisible };
    }
    return { ...current, profiles: next };
  }

  return { redirectVisibleName, isCurrentVisibleName, remapSubagentV2 };
}

function disableSubagentModels(
  config: CodexRoutingConfigV2["subagentV2"],
  models: string[] | undefined,
): CodexRoutingConfigV2["subagentV2"] {
  if (!config?.profiles || !models?.length) return config;
  const disabled = new Set(
    models.map((model) => model.trim().toLowerCase()).filter(Boolean),
  );
  if (!disabled.size) return config;
  let changed = false;
  const profiles = Object.fromEntries(
    Object.entries(config.profiles).map(([key, profile]) => {
      const model = profile.model?.trim().toLowerCase() || key.toLowerCase();
      if (!disabled.has(model) || profile.enabled === false) {
        return [key, profile];
      }
      changed = true;
      return [key, { ...profile, enabled: false }];
    }),
  );
  return changed ? { ...config, profiles } : config;
}

// 创建或更新 MultiRouter provider；草稿只在用户点击保存发布时写入数据库。
export function buildCodexMultiRouterWizardPlan(
  allProviders: Provider[],
  sourceProviders: Provider[],
  existingPlan?: Provider | null,
  options: WizardPlanBuildOptions = {},
): WizardPlanBuildResult {
  const existingRoutes = readWizardPlanRoutes(existingPlan);
  const {
    sources: collisionResolvedSources,
    sourceModelId,
    savedAliasRows,
  } = resolveWizardSourceModelContext(sourceProviders, existingRoutes);
  const resolvedSources = filterWizardProvidersByModelOrder(
    collisionResolvedSources,
    options.catalogModelOrder,
  );
  const selectedCanonicalByProvider = new Map(
    resolvedSources.map((provider) => [
      provider.id,
      new Set(canonicalWizardModelIds(provider, sourceModelId)),
    ]),
  );
  const canonicalSourceProviders = sourceProviders
    .filter((provider) => selectedCanonicalByProvider.has(provider.id))
    .map((provider) => {
      const selected = selectedCanonicalByProvider.get(provider.id)!;
      const models = readIncludedWizardModelCatalog(provider).filter((model) =>
        selected.has(model.model.trim()),
      );
      const settingsConfig = { ...provider.settingsConfig };
      delete settingsConfig.model_catalog;
      return {
        ...provider,
        settingsConfig: {
          ...settingsConfig,
          modelCatalog: {
            ...(readWizardModelCatalogConfig(provider) ?? {}),
            models,
          },
        },
      };
    })
    .filter(hasWizardModelCatalog);
  const existingRouting = existingPlan?.settingsConfig?.codexRouting as
    CodexRoutingConfig | undefined;
  const existingRoutingV2 =
    (existingRouting as { schemaVersion?: unknown } | undefined)
      ?.schemaVersion === 2
      ? (existingRouting as unknown as CodexRoutingConfigV2)
      : undefined;
  const hostedTools =
    options.hostedTools ??
    normalizeHostedToolsConfig(existingPlan?.settingsConfig?.hostedTools);
  const routes: CodexRoutingRouteV2[] = buildWizardRoutesFromSources(
    resolvedSources,
    [],
    sourceModelId,
    savedAliasRows,
  ).map((route) => {
    if (!options.catalogModelOrder) return route;
    const selectedSource = resolvedSources.find(
      (provider) => provider.id === route.targetProviderId,
    );
    const fullSource = collisionResolvedSources.find(
      (provider) => provider.id === route.targetProviderId,
    );
    if (!selectedSource || !fullSource) return route;
    const selectedModels = canonicalWizardModelIds(
      selectedSource,
      sourceModelId,
    );
    const followsCatalog =
      existingRoutes.find(
        (saved) => saved.targetProviderId === route.targetProviderId,
      )?.modelSelection?.mode !== "include" &&
      readIncludedWizardModelCatalog(selectedSource).length ===
        readIncludedWizardModelCatalog(fullSource).length;
    return {
      ...route,
      modelSelection: followsCatalog
        ? ({ mode: "all" } as const)
        : ({ mode: "include", models: selectedModels } as const),
    };
  });
  const requestedSpawnAgentModels: string[] =
    options.spawnAgentModels ?? initialWizardSpawnAgentModels(existingPlan);
  const subagentVersion = normalizeCodexSubagentVersion(
    options.subagentVersion ?? existingRouting?.subagentVersion,
  );
  const subagentNameRedirector = buildSubagentNameRedirector(
    existingRoutingV2?.routes ?? [],
    routes,
    resolvedSources,
    sourceModelId,
  );
  const subagentV2 = disableSubagentModels(
    subagentNameRedirector.remapSubagentV2(existingRouting?.subagentV2),
    options.disabledSubagentModels,
  );
  const routing: CodexRoutingConfigV2 = {
    ...(existingRoutingV2 ?? {}),
    schemaVersion: 2,
    enabled: true,
    subagentVersion,
    // New and upgraded plans default to High; explicit saved choices, including
    // the Profile opt-out, remain canonical.
    subagentReasoningEffort:
      existingRouting?.subagentReasoningEffort === undefined
        ? "high"
        : existingRouting.subagentReasoningEffort,
    subagentV2,
    spawnAgentModels: requestedSpawnAgentModels
      .map((model) => {
        const redirected = subagentNameRedirector.redirectVisibleName(model);
        if (redirected) return redirected;
        return subagentNameRedirector.isCurrentVisibleName(model)
          ? model
          : null;
      })
      .filter((model): model is string => Boolean(model)),
    routes,
  };
  const existingIds = new Set(allProviders.map((provider) => provider.id));
  const planId =
    existingPlan?.id ??
    options.planId ??
    (existingIds.has(CODEX_MULTI_ROUTER_DEFAULT_ID)
      ? `${CODEX_MULTI_ROUTER_DEFAULT_ID}-${Date.now()}`
      : CODEX_MULTI_ROUTER_DEFAULT_ID);
  const existingSettings = { ...(existingPlan?.settingsConfig ?? {}) };
  delete existingSettings.modelCatalog;
  delete existingSettings.model_catalog;
  const plan: Provider = {
    ...(existingPlan ?? {
      id: planId,
      name: CODEX_MULTI_ROUTER_DEFAULT_NAME,
      category: "custom",
      createdAt: Date.now(),
    }),
    id: planId,
    name:
      options.planName?.trim() ||
      existingPlan?.name ||
      CODEX_MULTI_ROUTER_DEFAULT_NAME,
    category: existingPlan?.category ?? "custom",
    settingsConfig: {
      ...existingSettings,
      auth: existingPlan?.settingsConfig?.auth ?? {},
      base_url: CODEX_MULTI_ROUTER_PROXY_BASE_URL,
      baseUrl: CODEX_MULTI_ROUTER_PROXY_BASE_URL,
      config: existingPlan?.settingsConfig?.config ?? null,
      codexRouting: routing,
      hostedTools,
    },
  };
  return { plan, sourceProviders: canonicalSourceProviders };
}
