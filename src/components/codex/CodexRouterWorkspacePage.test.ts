import {
  matchQuery,
  onlineManager,
  QueryClient,
  QueryClientProvider,
  type QueryKey,
  useQuery,
} from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import React from "react";
import { I18nextProvider } from "react-i18next";
import { toast } from "sonner";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { providersApi } from "@/lib/api";
import { codexSubagentConcurrencyApi } from "@/lib/api/codexSubagentConcurrency";
import {
  codexSubagentV2Api,
  type CodexSubagentV2MutationProvider,
} from "@/lib/api/codexSubagentV2";
import {
  readCodexModelCatalog,
  readIncludedCodexModelCatalog,
} from "@/utils/codexSpawnAgentCandidates";
import {
  fetchCodexOfficialFallbackModels,
  fetchCodexOauthModels,
  fetchModelsForConfig,
  refreshCodexOfficialModelCatalog,
  type CodexOfficialCatalogRefreshResult,
  type FetchedModel,
} from "@/lib/api/model-fetch";
import type {
  CodexMultiRouterModelCatalog,
  CodexRoutingProjectionStatus,
} from "@/lib/api/providers";
import {
  buildCodexModelReferenceIndex,
  resolveCodexRouteModelReference,
} from "@/lib/codexConfigSanitizer";
import { proxyApi } from "@/lib/api/proxy";
import { usageApi } from "@/lib/api/usage";
import { orchestrationProjectionQuery } from "@/lib/query/orchestration";
import {
  codexMultiRouterProjectionQueryKey,
  useProvidersQuery,
} from "@/lib/query/queries";
import type {
  CodexCatalogModel,
  CodexReasoningEffort,
  CodexRoutingAuthPolicy,
  Provider,
} from "@/types";
import type { ModelStats, PaginatedLogs, RequestLog } from "@/types/usage";
import type {
  CodexMultiRouterDiagnostics,
  RequestHealthSnapshot,
} from "@/types/proxy";
import type { CodexModelReasoningResolution } from "@/types/codexSubagentV2";
import { createLocalizedTestI18n } from "../../../tests/utils/localizedTestI18n";
import {
  applyMultiRouterSettingsDraft,
  buildMultiRouterRuntimeStatus,
  buildCodexProxyBaseUrl,
  buildModelCatalogForRoutes,
  buildRouteTrafficRows,
  collectRoutedCatalogModels,
  CodexRouterWorkspacePage,
  formatCodexCatalogModelLabel,
  recommendCodexCatalogModels,
  sortCodexCatalogModels,
  createRoutePolicyDraft,
  createDraftRoutingPlan,
  dedupeCodexRoutesBySemanticProvider,
  isRoutingPlan,
  mergeRoutePickerDraftIds,
  normalizeCodexRouteForSave,
  normalizeCodexRoutesForVisibleModelAliases,
  providerWithFetchedModelCatalog,
  projectCodexModelCatalog,
  reconcileCodexRoutingPlanForSave,
  readCodexRouting,
  resolveCodexRouterAuthFacadeLabel,
  routeSummaryDisplayName,
  serializeCodexRouteV2,
  validateProxyListenDraft,
  workspaceErrorMessage,
} from "./CodexRouterWorkspacePage";

const requestLogsFixture = vi.hoisted(() => ({
  value: { data: [], isLoading: false } as {
    data: PaginatedLogs | [];
    isLoading: boolean;
  },
}));
const useRequestLogsMock = vi.hoisted(() => vi.fn());

vi.mock("sonner", () => ({
  toast: {
    success: vi.fn(),
    error: vi.fn(),
    warning: vi.fn(),
  },
}));

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: {
    getGlobalProxyConfig: vi.fn().mockResolvedValue({
      listenAddress: "127.0.0.1",
      listenPort: 15721,
    }),
    diagnoseCodexMultiRouter: vi.fn(),
    getCodexGuardianStatus: vi.fn(),
    unlockCodexModelPicker: vi.fn(),
    getRequestHealthDiagnostics: vi.fn(),
  },
}));

vi.mock("@/lib/query/usage", () => ({
  usageKeys: {
    all: ["usage"],
  },
  useCodexSubagentUsageStats: () => ({
    data: {
      totals: {
        sessions: 0,
        inputTokens: 0,
        outputTokens: 0,
        totalTokens: 0,
      },
      agents: [],
      modelStats: [],
      providerModels: [],
    },
    isLoading: false,
    error: null,
  }),
  useSessionCollectionStatus: () => ({
    data: {
      revision: 0,
      phase: "not_started",
      imported: 0,
      deferred: 0,
      errorsCount: 0,
      intervalSecs: 60,
    },
    error: null,
  }),
  useRequestLogs: useRequestLogsMock,
}));

vi.mock("@/lib/api/usage", () => ({
  usageApi: {
    syncSessionUsage: vi.fn(),
    getModelStats: vi.fn(),
  },
}));

vi.mock("@/lib/api", () => ({
  providersApi: {
    add: vi.fn(),
    update: vi.fn(),
    updateCodexRouterIfUnchanged: vi.fn(),
    updateCodexSubagentPolicy: vi.fn(),
    getAll: vi.fn(),
    getCodexMultiRouterModelCatalog: vi.fn(),
    inspectCodexMultiRouterProjection: vi.fn(),
    inspectActiveCodexMultiRouterProjection: vi.fn(),
    retryCodexMultiRouterProjection: vi.fn(),
    getCodexMultiRouterRevision: vi.fn(),
    previewCodexMultiRouterMigration: vi.fn(),
    applyCodexMultiRouterMigration: vi.fn(),
  },
}));

vi.mock("@/lib/api/auth", () => ({
  authApi: {
    getCodexAccountPoolPolicy: vi.fn().mockResolvedValue({
      enabled: false,
      entries: [],
    }),
  },
}));

vi.mock("@/lib/api/model-fetch", () => ({
  fetchCodexOfficialFallbackModels: vi.fn(),
  fetchCodexOauthModels: vi.fn(),
  fetchModelsForConfig: vi.fn(),
  refreshCodexOfficialModelCatalog: vi.fn(),
}));

vi.mock("@/lib/api/codexEgressTimezone", () => ({
  codexEgressTimezoneApi: {
    monitorStatus: vi.fn().mockResolvedValue({
      state: "ready",
      detectedTimezone: "Asia/Taipei",
      detectedEgressIp: "2407:cdc0:…",
      detectedAt: 2_000,
      lastAttemptAt: 2_000,
      lastTrigger: "periodic",
      nextCheckAt: 2_900,
      monitorIntervalMinutes: 15,
      restartRequired: false,
    }),
    triggerAutomaticProbe: vi.fn(),
  },
}));

vi.mock("@/lib/api/codexSubagentV2", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/api/codexSubagentV2")>()),
  codexSubagentV2Api: {
    resolveModelReasoningCapability: vi.fn(),
    getReasoningCapabilities: vi.fn().mockResolvedValue({
      "deepseek-v4-flash": {
        supportKind: "effort_levels",
        source: "builtin",
        confidence: "confirmed",
        codexSelectableEfforts: [
          "none",
          "low",
          "medium",
          "high",
          "xhigh",
          "max",
        ],
        providerAcceptedEfforts: ["low", "high", "max"],
        providerDefaultEffort: "high",
        disableAllowed: true,
        effortMap: {
          low: "low",
          medium: "high",
          high: "high",
          xhigh: "high",
          max: "max",
        },
      },
    }),
    previewProfile: vi.fn().mockResolvedValue({
      providerKind: "third_party",
      requestedRoleName: "deepseek-v4-flash",
      effectiveRoleName: "deepseek-v4-flash",
      editableDescription: "Flash profile",
      description: "Flash profile",
      editableDeveloperInstructions: "Read only",
      developerInstructions: "Read only",
      nicknameCandidates: ["Flash"],
      model: "deepseek-v4-flash",
      modelProvider: "codex_model_router_v2",
      modelReasoningEffort: "medium",
      reasoningPolicy: "fixed",
      reasoningCapability: {
        supportKind: "effort_levels",
        source: "builtin",
        confidence: "confirmed",
        codexSelectableEfforts: [
          "none",
          "low",
          "medium",
          "high",
          "xhigh",
          "max",
        ],
        providerAcceptedEfforts: ["low", "high", "max"],
        providerDefaultEffort: "high",
        disableAllowed: true,
        effortMap: {
          low: "low",
          medium: "high",
          high: "high",
          xhigh: "high",
          max: "max",
        },
      },
      modelContextWindow: 128000,
      tomlPreview: 'model = "deepseek-v4-flash"',
      warnings: [],
    }),
    getProfileStatuses: vi.fn().mockResolvedValue({
      mode: "v2",
      generationSource: "configured_profiles",
      profiles: [
        {
          profileKey: "deepseek-v4-flash",
          model: "deepseek-v4-flash",
          providerKind: "third_party",
          enabled: true,
          routable: true,
          requestedRoleName: "deepseek-v4-flash",
          effectiveRoleName: "deepseek-v4-flash",
          modelProvider: "codex_model_router_v2",
          modelReasoningEffort: "medium",
          status: "generated",
          warnings: [],
        },
      ],
      warnings: [],
    }),
    updateProviderConfig: vi.fn(),
    initializeProviderConfig: vi.fn(),
    reconcileProviderProfiles: vi.fn(),
  },
}));

vi.mock("@/lib/api/codexSubagentConcurrency", () => ({
  CODEX_SUBAGENT_CONCURRENCY_LIMIT: 6,
  CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED: 2,
  codexSubagentConcurrencyApi: {
    get: vi.fn().mockResolvedValue({
      effective: 2,
      configured: null,
      defaulted: true,
    }),
    set: vi.fn(),
  },
}));

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
};

/// 创建可手动完成的 Promise，用来稳定复现多个 provider 并发刷新时的返回顺序。
function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function modelReasoningResolution(
  model: string,
  efforts: CodexReasoningEffort[] = [],
  defaultEffort: CodexReasoningEffort = "medium",
): CodexModelReasoningResolution {
  return {
    model,
    source: efforts.length ? "official" : "unknown",
    fingerprint: efforts.length ? `official-${model}` : "",
    capability: null,
    resolved: {
      supportKind: efforts.length ? "effort_levels" : "unknown",
      confidence: efforts.length ? "confirmed" : "unverified",
      codexSelectableEfforts: efforts.filter((effort) => effort !== "none"),
      providerAcceptedEfforts: efforts,
      providerDefaultEffort: efforts.length ? defaultEffort : null,
      disableAllowed: efforts.includes("none"),
      effortMap: {},
    },
    hasDetectionCandidate: false,
    detection: null,
  };
}

/// 为刷新类测试补齐真实的启用 route，避免把 provider 存在误当成已在当前方案中勾选。
function withEnabledProviderRoute(
  plan: Provider,
  provider: Provider,
): Provider {
  const models = provider.settingsConfig?.modelCatalog?.models ?? [];
  const route = normalizeCodexRouteForSave(
    {
      label: provider.name,
      enabled: true,
      targetProviderId: provider.id,
      modelSelection: { mode: "all" },
      match: {
        models: models.map((model: { model: string }) => model.model),
        prefixes: [],
      },
      upstream: { auth: { source: "provider_config" } },
    },
    0,
    new Set<string>(),
  );
  return {
    ...plan,
    settingsConfig: {
      ...plan.settingsConfig,
      codexRouting: {
        schemaVersion: 2,
        enabled: true,
        defaultRouteId: route.id,
        spawnAgentModels: models
          .map((model: { model: string }) => model.model)
          .slice(0, 5),
        routes: [serializeCodexRouteV2(route, 0)],
      },
    },
  };
}

function savedRouterCatalog(
  routerProviderId: string,
  routes: Array<{
    visibleModel: string;
    routeId: string;
    targetProviderId: string;
    routeLabel?: string;
    canonicalModel?: string;
    upstreamModel?: string;
  }> = [],
): CodexMultiRouterModelCatalog {
  return {
    routerProviderId,
    modelCatalog: {
      models: routes.map(
        ({ visibleModel, targetProviderId, upstreamModel }) => ({
          model: visibleModel,
          targetProviderId,
          upstreamModel: upstreamModel ?? visibleModel,
        }),
      ),
      spawnAgentModels: [],
      displayNameStyle: "model",
    },
    sourceModelOrder: routes.map(({ visibleModel }) => visibleModel),
    routes: routes.map((route) => ({
      canonicalModel: route.visibleModel,
      upstreamModel: route.visibleModel,
      targetProviderName: route.targetProviderId,
      apiFormat: "openai_responses",
      apiFormatSource: "provider",
      authOwner: "provider_config",
      capabilitySources: {
        contextWindow: "provider",
        inputModalities: "provider",
        reasoning: "provider",
        codexCache: "provider",
      },
      ...route,
    })),
  };
}

let savedProviders: Provider[];

function savedCatalogFixture(providerId: string): CodexMultiRouterModelCatalog {
  const providersById = new Map(
    savedProviders.map((provider) => [provider.id, provider]),
  );
  const router = providersById.get(providerId) ?? null;
  const catalog = projectCodexModelCatalog(router, providersById);
  const routes = readCodexRouting(router)?.routes ?? [];
  const sourceCatalog = router?.settingsConfig.codexRouting?.modelOrder
    ? projectCodexModelCatalog(
        {
          ...router,
          settingsConfig: {
            ...router.settingsConfig,
            codexRouting: {
              ...router.settingsConfig.codexRouting,
              modelOrder: undefined,
            },
          },
        },
        providersById,
      )
    : catalog;
  const result = savedRouterCatalog(
    providerId,
    catalog.models.flatMap((model) => {
      const source = providersById.get(model.targetProviderId ?? "");
      const route = routes.find(
        (entry) =>
          entry.enabled !== false && entry.targetProviderId === source?.id,
      );
      if (!source || !route?.id) return [];
      const index = buildCodexModelReferenceIndex(
        readCodexModelCatalog(source).models,
      );
      return [
        {
          routeId: route.id,
          routeLabel: route.label,
          targetProviderId: source.id,
          visibleModel: model.model,
          canonicalModel:
            resolveCodexRouteModelReference(
              model.model,
              index,
              route.aliases,
            ) ?? model.model,
          upstreamModel:
            model.upstreamModel ?? model.upstream_model ?? model.model,
        },
      ];
    }),
  );
  return {
    ...result,
    modelCatalog: { ...result.modelCatalog, ...catalog },
    sourceModelOrder: sourceCatalog.models.map(({ model }) => model),
  };
}

function setSavedProviders(ui: React.ReactElement) {
  if (ui.type === CodexRouterWorkspacePage) {
    savedProviders = (ui.props as { providers: Provider[] }).providers;
  }
}

function renderWorkspace(ui: React.ReactElement) {
  setSavedProviders(ui);
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const result = render(
    React.createElement(QueryClientProvider, { client: queryClient }, ui),
  );
  const rerenderWorkspace = (nextUi: React.ReactElement) => {
    setSavedProviders(nextUi);
    result.rerender(
      React.createElement(QueryClientProvider, { client: queryClient }, nextUi),
    );
  };
  return {
    ...result,
    queryClient,
    rerenderWorkspace,
    rerenderSavedCatalogWorkspace: (nextUi: React.ReactElement) =>
      act(async () => {
        rerenderWorkspace(nextUi);
      }),
  };
}

function expectInvalidatedQueryRoots(
  queryClient: QueryClient,
  invalidate: { mock: { calls: unknown[][] } },
  expectedRoots: readonly QueryKey[],
) {
  type QueryFilter = {
    queryKey?: QueryKey;
    predicate?: (query: Parameters<typeof matchQuery>[1]) => boolean;
  };

  const coveredRoots = expectedRoots.filter((queryKey) =>
    invalidate.mock.calls.some(([rawFilter]) => {
      if (!rawFilter || typeof rawFilter !== "object") return false;
      const filter = rawFilter as QueryFilter;
      const query = queryClient
        .getQueryCache()
        .build(queryClient, { queryKey });
      if (filter.predicate?.(query)) return true;
      return filter.queryKey
        ? matchQuery({ queryKey: filter.queryKey }, query)
        : false;
    }),
  );

  expect(coveredRoots).toEqual(expectedRoots);
}

async function renderSavedCatalogWorkspace(ui: React.ReactElement) {
  let view!: ReturnType<typeof renderWorkspace>;
  await act(async () => {
    view = renderWorkspace(ui);
  });
  return view;
}

async function renderOfficialCatalogStatus(
  source: Provider,
  plan: Provider,
  isCodexTakeoverActive = true,
  activeProviderId = isCodexTakeoverActive ? plan.id : undefined,
) {
  const i18n = await createLocalizedTestI18n();
  const workspaceWithActiveProvider = (providerId?: string) =>
    React.createElement(
      I18nextProvider,
      { i18n },
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: isCodexTakeoverActive,
        isCodexTakeoverActive,
        activeProviderId: providerId,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
  const view = renderWorkspace(workspaceWithActiveProvider(activeProviderId));
  return {
    ...view,
    switchActiveProvider: (providerId: string) =>
      view.rerenderSavedCatalogWorkspace(
        workspaceWithActiveProvider(providerId),
      ),
  };
}

describe("inactive workspace views", () => {
  it("opens Model sources without projecting model rows for other tabs", async () => {
    const user = userEvent.setup();
    const readDescription = vi.fn(() => "Projected model description");
    const source: Provider = {
      id: "model-source",
      name: "Test model source",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "test-model",
              get description() {
                return readDescription();
              },
            },
          ],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([], []),
      source,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "sources",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    expect(screen.getByText("Test model source")).toBeInTheDocument();
    expect(readDescription).not.toHaveBeenCalled();

    await user.click(screen.getByRole("tab", { name: "Model order" }));
    expect(readDescription).toHaveBeenCalled();
    expect(
      screen.getByRole("button", {
        name: "Make test-model the favorite model",
      }),
    ).toBeInTheDocument();
  });

  it("only refreshes guardian diagnostics while the Link view is open", async () => {
    const user = userEvent.setup();
    const plan = createDraftRoutingPlan([], []);
    const { queryClient } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(proxyApi.getCodexGuardianStatus).toHaveBeenCalledTimes(1),
    );
    await user.click(screen.getByRole("button", { name: /^Routing/ }));
    await act(() =>
      queryClient.invalidateQueries({ queryKey: ["codexGuardianStatus"] }),
    );
    expect(proxyApi.getCodexGuardianStatus).toHaveBeenCalledTimes(1);

    await user.click(screen.getByRole("button", { name: /^Link/ }));
    await waitFor(() =>
      expect(proxyApi.getCodexGuardianStatus).toHaveBeenCalledTimes(2),
    );
  });

  it("keeps Routing badges without processing unchanged logs on a proxy status update", async () => {
    const user = userEvent.setup();
    const readRequestedModel = vi.fn(() => "test-model");
    const source: Provider = {
      id: "model-source",
      name: "Test model source",
      settingsConfig: { modelCatalog: { models: [{ model: "test-model" }] } },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([], []),
      source,
    );
    const providers = [source, plan];
    requestLogsFixture.value = {
      data: {
        data: [
          {
            ...createCodexProxyLog({ providerId: source.id }),
            get requestModel() {
              return readRequestedModel();
            },
          },
        ],
        total: 1,
        page: 0,
        pageSize: 50,
      },
      isLoading: false,
    };
    const props = {
      providers,
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "status" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };
    const { rerenderWorkspace } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );

    expect(readRequestedModel).toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: /^Routing/ }));
    readRequestedModel.mockClear();
    rerenderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        ...props,
        isProxyRunning: false,
      }),
    );

    expect(
      screen.getByRole("button", { name: /^Protocol.*1 models/ }),
    ).toBeInTheDocument();
    expect(readRequestedModel).not.toHaveBeenCalled();
  });
});

/// 构造状态页所需的最小代理日志；测试只关心 Codex 最近一次真实转发是否成功。
function createCodexProxyLog(overrides: Partial<RequestLog> = {}): RequestLog {
  return {
    requestId: "req-1",
    providerId: "codex-router",
    providerName: "Codex MultiRouter",
    appType: "codex",
    model: "gpt-5.4-mini",
    requestModel: "gpt-5.4-mini",
    costMultiplier: "1",
    inputTokens: 1,
    outputTokens: 1,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
    inputCostUsd: "0",
    outputCostUsd: "0",
    cacheReadCostUsd: "0",
    cacheCreationCostUsd: "0",
    totalCostUsd: "0",
    isStreaming: false,
    latencyMs: 100,
    statusCode: 200,
    createdAt: Date.now(),
    dataSource: "proxy",
    ...overrides,
  };
}

beforeEach(() => {
  savedProviders = [];
  vi.mocked(providersApi.getCodexMultiRouterModelCatalog)
    .mockReset()
    .mockImplementation(async (providerId) => savedCatalogFixture(providerId));
  requestLogsFixture.value = { data: [], isLoading: false };
  useRequestLogsMock
    .mockClear()
    .mockImplementation(() => requestLogsFixture.value);
  vi.mocked(proxyApi.getCodexGuardianStatus).mockReset().mockResolvedValue({
    active: false,
    codexRunning: false,
    cdpAvailable: false,
    injectedTargetCount: 0,
    injected: false,
    lastEvent: "",
    message: "",
  });
  vi.mocked(toast.success)
    .mockReset()
    .mockImplementation((_message, options) => options?.id ?? "order-save");
  vi.mocked(toast.error).mockReset();
  vi.mocked(toast.warning).mockReset();
  vi.mocked(usageApi.getModelStats).mockReset().mockResolvedValue([]);
  vi.mocked(usageApi.syncSessionUsage).mockReset().mockResolvedValue({
    imported: 0,
    skipped: 0,
    filesScanned: 0,
    suspectedDuplicates: 0,
    deferredFiles: 0,
    errors: [],
  });
  vi.mocked(codexSubagentV2Api.resolveModelReasoningCapability).mockReset();
  vi.mocked(
    codexSubagentV2Api.resolveModelReasoningCapability,
  ).mockImplementation(async (settings, _provider, model) => {
    const declared = readIncludedCodexModelCatalog({
      settingsConfig: settings,
    }).models.find((entry) => entry.model === model)?.reasoning;
    return modelReasoningResolution(
      model,
      declared?.supportedEfforts ?? [],
      declared?.defaultEffort ?? "medium",
    );
  });
  vi.mocked(fetchCodexOfficialFallbackModels).mockReset();
  vi.mocked(fetchCodexOauthModels).mockReset();
  vi.mocked(fetchModelsForConfig).mockReset();
  vi.mocked(refreshCodexOfficialModelCatalog).mockReset();
  vi.mocked(proxyApi.unlockCodexModelPicker).mockReset();
  vi.mocked(proxyApi.getRequestHealthDiagnostics).mockReset();
  vi.mocked(proxyApi.getRequestHealthDiagnostics).mockResolvedValue({
    config: {
      enabled: true,
      optimizationMode: "diagnose",
      largeRequestThresholdBytes: 512 * 1024,
      maxCodexInputTokens: 200_000,
      reviewTimeoutSeconds: 60,
      reviewMode: "first_large_request",
      summarizeAndRestartEnabled: false,
      windowsNotificationsEnabled: true,
      windowsNotificationSnoozeHours: 24,
      windowsNotificationsSnoozedUntilMs: null,
    },
    diagnostics: [],
  } satisfies RequestHealthSnapshot);
  vi.mocked(providersApi.add).mockResolvedValue(true);
  vi.mocked(providersApi.update).mockResolvedValue(true);
  vi.mocked(providersApi.updateCodexRouterIfUnchanged).mockResolvedValue(
    undefined,
  );
  vi.mocked(providersApi.getAll).mockResolvedValue({});
  vi.mocked(providersApi.inspectCodexMultiRouterProjection).mockResolvedValue({
    schemaVersion: 1,
    routerProviderId: "codex-multirouter",
    state: "ready",
    dependencyFingerprint: "test-fingerprint",
    generatedAt: "2026-08-21T00:00:00Z",
    warnings: [],
    routes: [],
    lastErrorCode: null,
    lastError: null,
  } satisfies CodexRoutingProjectionStatus);
  vi.mocked(providersApi.retryCodexMultiRouterProjection).mockResolvedValue({
    schemaVersion: 1,
    routerProviderId: "codex-multirouter",
    state: "ready",
    dependencyFingerprint: "test-fingerprint",
    generatedAt: "2026-08-21T00:00:00Z",
    warnings: [],
    routes: [],
    lastErrorCode: null,
    lastError: null,
  } satisfies CodexRoutingProjectionStatus);
  vi.mocked(providersApi.getCodexMultiRouterRevision).mockReset();
  vi.mocked(providersApi.previewCodexMultiRouterMigration).mockReset();
  vi.mocked(providersApi.applyCodexMultiRouterMigration).mockReset();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("Model order real drag sensors", () => {
  let restoreGeometry: () => void;

  beforeEach(() => {
    // jsdom has neither PointerEvent fields nor layout. Supply only those browser
    // primitives; keep dnd-kit, its sensors, collision detection and handlers real.
    if (typeof window.PointerEvent === "undefined") {
      class TestPointerEvent extends MouseEvent {
        readonly isPrimary: boolean;
        readonly pointerId: number;
        readonly pointerType: string;

        constructor(type: string, init: PointerEventInit = {}) {
          super(type, init);
          this.isPrimary = init.isPrimary ?? true;
          this.pointerId = init.pointerId ?? 1;
          this.pointerType = init.pointerType ?? "mouse";
        }
      }
      vi.stubGlobal("PointerEvent", TestPointerEvent);
    }
    const actualRect = HTMLElement.prototype.getBoundingClientRect;
    const geometry = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const selector = 'button[aria-label^="Drag order-"]';
        const handle = this.matches(selector)
          ? this
          : Array.from(this.children).find((child) => child.matches(selector));
        if (!(handle instanceof HTMLElement)) return actualRect.call(this);
        const handles = Array.from(document.querySelectorAll(selector));
        const index = handles.indexOf(handle);
        if (index < 0) return actualRect.call(this);
        const translation = handle.parentElement?.style.transform.match(
          /translate3d\(([-\d.]+)px,\s*([-\d.]+)px,/,
        );
        const x =
          (index < 8 ? 100 : 650) +
          (this === handle ? 10 : 0) +
          Number(translation?.[1] ?? 0);
        const y =
          100 +
          (index < 8 ? index : index - 8) * 60 +
          (this === handle ? 10 : 0) +
          Number(translation?.[2] ?? 0);
        const width = this === handle ? 24 : 400;
        const height = this === handle ? 24 : 44;
        return {
          x,
          y,
          top: y,
          left: x,
          right: x + width,
          bottom: y + height,
          width,
          height,
          toJSON: () => ({ x, y, width, height }),
        };
      });
    restoreGeometry = () => geometry.mockRestore();
  });

  afterEach(() => {
    restoreGeometry();
    vi.unstubAllGlobals();
  });

  function modelOrder() {
    return screen
      .getAllByRole("button", { name: /^Drag / })
      .map((handle) => handle.getAttribute("aria-label")?.slice(5));
  }

  async function renderModelOrder(
    options: {
      models?: CodexCatalogModel[];
      routing?: Record<string, unknown>;
      config?: string;
      sourceSettings?: Record<string, unknown>;
      sourceName?: string;
    } = {},
  ) {
    const source: Provider = {
      id: "drag-source",
      name: options.sourceName ?? "Drag Source",
      category: "custom",
      settingsConfig: {
        auth: { OPENAI_API_KEY: "test-only-credential" },
        ...options.sourceSettings,
        modelCatalog: {
          spawnAgentModels: ["order-c", "order-a"],
          models: options.models ?? [
            {
              model: "order-a",
              upstreamModel: "wire-a",
              displayName: "First model",
              sortIndex: 0,
              contextWindow: 128000,
              supportsImage: true,
            },
            { model: "order-b", sortIndex: 1, contextWindow: 64000 },
            { model: "order-c", sortIndex: 2, supportsImage: false },
          ],
        },
      },
    };
    const enabledPlan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const plan: Provider = {
      ...enabledPlan,
      settingsConfig: {
        ...enabledPlan.settingsConfig,
        ...(options.config ? { config: options.config } : {}),
        codexRouting: {
          ...enabledPlan.settingsConfig.codexRouting,
          spawnAgentModels: ["order-c", "order-a", "order-b"],
          routes: enabledPlan.settingsConfig.codexRouting.routes.map(
            (route: Record<string, unknown>) => ({
              ...route,
              aliases: source.settingsConfig.modelCatalog.models.some(
                (model: CodexCatalogModel) => model.upstreamModel === "wire-a",
              )
                ? { "order-a": "wire-a" }
                : {},
            }),
          ),
          ...options.routing,
        },
      },
    };
    const snapshot = JSON.stringify({ source, plan });
    const elementFor = (providers: Provider[]) =>
      React.createElement(CodexRouterWorkspacePage, {
        providers,
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "model-order" as const,
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      });
    const initialElement = elementFor([source, plan]);
    return {
      source,
      plan,
      snapshot,
      elementFor,
      initialElement,
      rendered: await renderSavedCatalogWorkspace(initialElement),
    };
  }

  describe("Model order save ownership", () => {
    it.each(["ready", "pending", "not_required", null, undefined] as const)(
      "reconciles mounted projection queries from a model-order save returning %s",
      async (state) => {
        const { plan, rendered } = await renderModelOrder();
        const { queryClient } = rendered;
        const inactive = state === "not_required" || state === null;
        const activeRouterId = inactive ? "different-active-router" : plan.id;
        const active: CodexRoutingProjectionStatus = {
          schemaVersion: 2,
          routerProviderId: activeRouterId,
          state: "ready",
          dependencyFingerprint: "before-save",
          generatedAt: "2026-01-01T00:00:00Z",
          warnings: [],
          routes: [],
        };
        const selected = inactive
          ? {
              ...active,
              routerProviderId: plan.id,
              state: "not_required" as const,
            }
          : active;
        const saved =
          state == null
            ? state
            : { ...selected, state, dependencyFingerprint: "order-saved" };
        const readActive = vi.mocked(
          providersApi.inspectActiveCodexMultiRouterProjection,
        );
        const readRouter = vi.mocked(
          providersApi.inspectCodexMultiRouterProjection,
        );
        readActive.mockResolvedValue(active);
        readRouter.mockResolvedValue(selected);
        vi.mocked(
          providersApi.updateCodexRouterIfUnchanged,
        ).mockResolvedValueOnce(saved);
        const activeKey = orchestrationProjectionQuery.queryKey;
        const routerKey = codexMultiRouterProjectionQueryKey(plan.id);
        function ProjectionQueries() {
          useQuery(orchestrationProjectionQuery);
          useQuery({
            queryKey: routerKey,
            queryFn: () =>
              providersApi.inspectCodexMultiRouterProjection(plan.id),
          });
          return null;
        }
        render(
          React.createElement(
            QueryClientProvider,
            { client: queryClient },
            React.createElement(ProjectionQueries),
          ),
        );
        await waitFor(() => {
          expect(queryClient.getQueryData(activeKey)).toEqual(active);
          expect(queryClient.getQueryData(routerKey)).toEqual(selected);
        });
        const activeReadsBeforeSave = readActive.mock.calls.length;
        const routerReadsBeforeSave = readRouter.mock.calls.length;
        await userEvent.selectOptions(
          screen.getByRole("combobox", { name: "Model display" }),
          "model",
        );
        await userEvent.click(
          screen.getByRole("button", { name: "Save order" }),
        );
        await waitFor(() =>
          expect(
            screen.getByRole("combobox", { name: "Model display" }),
          ).toBeEnabled(),
        );

        expect(
          providersApi.updateCodexRouterIfUnchanged,
        ).toHaveBeenCalledOnce();
        expect(readActive).toHaveBeenCalledTimes(
          activeReadsBeforeSave + (state === undefined ? 1 : 0),
        );
        expect(readRouter).toHaveBeenCalledTimes(
          routerReadsBeforeSave + (state == null ? 1 : 0),
        );
        expect(queryClient.getQueryData(activeKey)).toEqual(
          inactive ? active : (saved ?? active),
        );
        expect(queryClient.getQueryData(routerKey)).toEqual(saved ?? selected);
      },
    );

    it.each(["resolve", "reject"] as const)(
      "isolates an old plan save %s from the current plan and its draft",
      async (outcome) => {
        const saving = createDeferred<
          CodexRoutingProjectionStatus | null | undefined
        >();
        vi.mocked(
          providersApi.updateCodexRouterIfUnchanged,
        ).mockReturnValueOnce(saving.promise);
        const { source, plan, elementFor, rendered } = await renderModelOrder();
        await userEvent.selectOptions(
          screen.getByRole("combobox", { name: "Model display" }),
          "model",
        );
        await userEvent.click(
          screen.getByRole("button", { name: "Save order" }),
        );
        await waitFor(() =>
          expect(
            providersApi.updateCodexRouterIfUnchanged,
          ).toHaveBeenCalledOnce(),
        );
        const nextPlan: Provider = {
          ...plan,
          id: "next-order-plan",
          name: "Next ordering plan",
          settingsConfig: {
            ...plan.settingsConfig,
            codexRouting: {
              ...plan.settingsConfig.codexRouting,
              modelOrder: ["order-c", "order-b", "order-a"],
            },
          },
        };
        await rendered.rerenderSavedCatalogWorkspace(
          elementFor([source, nextPlan]),
        );
        await waitFor(() =>
          expect(modelOrder()).toEqual(["order-c", "order-b", "order-a"]),
        );
        expect(
          screen.getByRole("combobox", { name: "Model display" }),
        ).toBeEnabled();
        await userEvent.selectOptions(
          screen.getByRole("combobox", { name: "Model display" }),
          "model-provider",
        );
        await act(async () => {
          if (outcome === "resolve") saving.resolve(undefined);
          else saving.reject(new Error("old ordering save failed"));
          await saving.promise.catch(() => undefined);
        });
        expect(modelOrder()).toEqual(["order-c", "order-b", "order-a"]);
        expect(
          screen.getByRole("combobox", { name: "Model display" }),
        ).toHaveValue("model-provider");
        expect(
          screen.getByRole("button", { name: "Save order" }),
        ).toBeEnabled();
        expect(
          screen.queryByText(/old ordering save failed/),
        ).not.toBeInTheDocument();
        expect(
          screen.queryByText(/Saved the display order/),
        ).not.toBeInTheDocument();
        expect(
          providersApi.inspectCodexMultiRouterProjection,
        ).not.toHaveBeenCalled();
        expect(toast.success).not.toHaveBeenCalled();
        expect(toast.error).not.toHaveBeenCalled();
        expect(toast.warning).not.toHaveBeenCalled();
      },
    );

    it("does not write a captured plan after canonical replacement during reasoning preflight", async () => {
      const reasoning = createDeferred<CodexModelReasoningResolution>();
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockReturnValue(reasoning.promise);
      const { source, plan, elementFor, rendered } = await renderModelOrder();
      await waitFor(() =>
        expect(
          codexSubagentV2Api.resolveModelReasoningCapability,
        ).toHaveBeenCalled(),
      );
      await userEvent.selectOptions(
        screen.getByRole("combobox", { name: "Model display" }),
        "model",
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));
      expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
      expect(providersApi.update).not.toHaveBeenCalled();
      const replacement: Provider = {
        ...plan,
        settingsConfig: {
          ...plan.settingsConfig,
          config: 'model = "order-b"\n',
          codexRouting: {
            ...plan.settingsConfig.codexRouting,
            modelDisplayStyle: "model-provider",
          },
        },
      };
      await rendered.rerenderSavedCatalogWorkspace(
        elementFor([source, replacement]),
      );
      await waitFor(() =>
        expect(
          screen.getByRole("combobox", { name: "Model display" }),
        ).toHaveValue("model-provider"),
      );
      await act(async () => {
        reasoning.resolve(
          modelReasoningResolution("order-a", ["high", "max"], "max"),
        );
        await reasoning.promise;
      });
      expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
      expect(providersApi.update).not.toHaveBeenCalled();
      expect(
        screen.getByRole("combobox", { name: "Model display" }),
      ).toHaveValue("model-provider");
      expect(
        screen.getByRole("combobox", { name: "Model display" }),
      ).toBeEnabled();
      expect(
        screen.queryByText(/Saved the display order/),
      ).not.toBeInTheDocument();
    });

    it.each(["hide", "restore"] as const)(
      "isolates an old source %s completion and requires source compare-and-set",
      async (action) => {
        vi.spyOn(window, "confirm").mockReturnValue(true);
        const saving = createDeferred<boolean>();
        vi.mocked(providersApi.update).mockReturnValueOnce(saving.promise);
        const { source, plan, elementFor, rendered } = await renderModelOrder({
          models: [
            { model: "order-a" },
            {
              model: "order-b",
              ...(action === "restore" ? { enabled: false } : {}),
            },
          ],
        });
        if (action === "restore") {
          await userEvent.click(screen.getByText(/Hidden models \(1\)/));
          await userEvent.click(
            screen.getByRole("button", { name: "Restore" }),
          );
        } else {
          await userEvent.click(
            screen.getByRole("button", { name: "Remove order-a" }),
          );
        }
        await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
        const nextPlan = {
          ...plan,
          id: "next-order-plan",
          name: "Next ordering plan",
        };
        await rendered.rerenderSavedCatalogWorkspace(
          elementFor([source, nextPlan]),
        );
        await act(async () => {
          saving.resolve(true);
          await saving.promise;
        });
        expect(modelOrder()).toContain("order-a");
        expect(
          screen.queryByText(/Hidden order-a;|Restored order-b;/),
        ).not.toBeInTheDocument();
        expect(
          screen.getByRole("combobox", { name: "Model display" }),
        ).toBeEnabled();
        expect(providersApi.update).toHaveBeenCalledWith(
          expect.objectContaining({ id: source.id }),
          "codex",
          undefined,
          source,
        );
        expect(
          providersApi.updateCodexRouterIfUnchanged,
        ).not.toHaveBeenCalled();
      },
    );

    it.each([0, 32_768])(
      "preserves the draft across equivalent provider refreshes without serializing %i extra catalog bytes",
      async (extraBytes) => {
        const { source, plan, elementFor, rendered } = await renderModelOrder({
          sourceSettings: { extra: "x".repeat(extraBytes) },
        });
        await waitFor(() =>
          expect(
            codexSubagentV2Api.resolveModelReasoningCapability,
          ).toHaveBeenCalled(),
        );
        const serialization = vi.spyOn(JSON, "stringify");
        try {
          await userEvent.click(
            screen.getByRole("button", {
              name: "Make order-b the favorite model",
            }),
          );
          for (let index = 0; index < 3; index += 1) {
            await rendered.rerenderSavedCatalogWorkspace(
              elementFor([
                { ...source, settingsConfig: { ...source.settingsConfig } },
                { ...plan, settingsConfig: { ...plan.settingsConfig } },
              ]),
            );
          }
          const serializedSnapshots = serialization.mock.calls.filter(
            ([value]) =>
              value?.id === plan.id ||
              value?.id === source.id ||
              (typeof value?.model === "string" &&
                value.model.startsWith("order-")) ||
              (Array.isArray(value) &&
                value[0]?.id === plan.id &&
                Array.isArray(value[1]?.models)),
          );
          expect(serializedSnapshots).toHaveLength(0);
          expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]);
        } finally {
          serialization.mockRestore();
        }
      },
    );

    it("uses the canonical provider snapshot as a compare-and-set precondition", async () => {
      const { plan } = await renderModelOrder();
      await userEvent.selectOptions(
        screen.getByRole("combobox", { name: "Model display" }),
        "model",
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));
      await screen.findByText(/Saved the display order for 3 models/);
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledWith(
        expect.objectContaining({ id: plan.id }),
        plan,
      );
      expect(providersApi.update).not.toHaveBeenCalled();
    });

    it("keeps completed save feedback after the same router reloads from storage", async () => {
      const { source, elementFor, rendered } = await renderModelOrder();
      await userEvent.click(
        screen.getByRole("button", { name: "Make order-c the favorite model" }),
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));
      const savedMessage =
        "Saved the display order for 3 models to this router.";
      await screen.findByText(savedMessage);
      expect(
        vi.mocked(toast.success).mock.calls.map(([message]) => message),
      ).toEqual([savedMessage]);
      expect(
        providersApi.inspectCodexMultiRouterProjection,
      ).not.toHaveBeenCalled();

      const [[saved]] = vi.mocked(providersApi.updateCodexRouterIfUnchanged)
        .mock.calls;
      await rendered.rerenderSavedCatalogWorkspace(elementFor([source, saved]));

      expect(modelOrder()).toEqual(["order-c", "order-a", "order-b"]);
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
      expect(screen.getByText(savedMessage)).toBeInTheDocument();
      expect(toast.success).toHaveBeenCalledOnce();
      expect(toast.warning).not.toHaveBeenCalled();
    });

    it("uses a newer saved router for ordering after an optimistic settings edit", async () => {
      const { source, plan, elementFor, rendered } = await renderModelOrder();
      const user = userEvent.setup();
      await user.click(screen.getByRole("tab", { name: "Route rules" }));
      await user.click(screen.getByRole("button", { name: "Rename" }));
      const name = screen.getByPlaceholderText(
        "For example: Codex MultiRouter",
      );
      fireEvent.change(name, { target: { value: "Renamed order plan" } });
      await user.click(screen.getByRole("button", { name: "Save settings" }));
      await screen.findByText(/Multi-route settings saved/);

      const [[submitted]] = vi.mocked(providersApi.update).mock.calls;
      expect(submitted.name).toBe("Renamed order plan");
      const { settingsConfig, ...providerFields } = plan;
      const samePlanWithReorderedFields = { settingsConfig, ...providerFields };
      rendered.rerenderWorkspace(
        elementFor([source, samePlanWithReorderedFields]),
      );
      expect(
        screen.getByText("Renamed order plan", { selector: "div" }),
      ).toBeInTheDocument();

      const persisted: Provider = {
        ...submitted,
        settingsConfig: {
          ...submitted.settingsConfig,
          config: 'model = "order-c"\n',
          codexRouting: {
            ...submitted.settingsConfig.codexRouting,
            modelOrder: ["order-c", "order-b", "order-a"],
          },
        },
      };
      expect(persisted.id).toBe(plan.id);
      await rendered.rerenderSavedCatalogWorkspace(
        elementFor([source, persisted]),
      );

      await user.click(screen.getByRole("tab", { name: "Model order" }));
      expect(modelOrder()).toEqual(["order-c", "order-b", "order-a"]);
      await user.click(
        screen.getByRole("button", { name: "Make order-b the favorite model" }),
      );
      await user.click(screen.getByRole("button", { name: "Save order" }));
      await screen.findByText(/Saved the display order for 3 models/);
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledWith(
        expect.objectContaining({
          settingsConfig: expect.objectContaining({
            codexRouting: expect.objectContaining({
              modelOrder: ["order-b", "order-c", "order-a"],
            }),
          }),
        }),
        persisted,
      );
      expect(providersApi.update).toHaveBeenCalledOnce();
    });

    it("does not finish a newer plan mutation when the old save completes", async () => {
      const first = createDeferred<
        CodexRoutingProjectionStatus | null | undefined
      >();
      const second = createDeferred<
        CodexRoutingProjectionStatus | null | undefined
      >();
      vi.mocked(providersApi.updateCodexRouterIfUnchanged)
        .mockReturnValueOnce(first.promise)
        .mockReturnValueOnce(second.promise);
      const { source, plan, elementFor, rendered } = await renderModelOrder();
      await userEvent.selectOptions(
        screen.getByRole("combobox", { name: "Model display" }),
        "model",
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));
      await waitFor(() =>
        expect(
          providersApi.updateCodexRouterIfUnchanged,
        ).toHaveBeenCalledOnce(),
      );
      const nextPlan = {
        ...plan,
        id: "next-order-plan",
        name: "Next ordering plan",
      };
      await rendered.rerenderSavedCatalogWorkspace(
        elementFor([source, nextPlan]),
      );
      await waitFor(() =>
        expect(
          screen.getByRole("combobox", { name: "Model display" }),
        ).toBeEnabled(),
      );
      await userEvent.selectOptions(
        screen.getByRole("combobox", { name: "Model display" }),
        "model-provider",
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));
      await waitFor(() =>
        expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(
          2,
        ),
      );
      await act(async () => {
        first.resolve(undefined);
        await first.promise;
      });
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
      expect(
        screen.getByRole("combobox", { name: "Model display" }),
      ).toBeDisabled();
      expect(
        screen.queryByText(/Saved the display order/),
      ).not.toBeInTheDocument();
      await act(async () => {
        second.resolve(undefined);
        await second.promise;
      });
      await screen.findByText(/Saved the display order for 3 models/);
      expect(
        screen.getByRole("combobox", { name: "Model display" }),
      ).toHaveValue("model-provider");
    });
  });

  it("top-aligns all model-order controls independently of the wrapped effort hint", async () => {
    await renderModelOrder({
      models: [
        {
          model: "gpt-6.1-sol-sublyx-with-a-long-provider-alias",
          reasoning: {
            ...reasoning(["low", "high"], "low"),
            supportedEfforts: ["medium", "high", "xhigh"],
            defaultEffort: "medium",
          },
        },
      ],
      routing: { defaultReasoningEffort: "xhigh" },
    });
    const display = screen.getByRole("combobox", { name: "Model display" });
    const sort = screen.getByRole("combobox", { name: "Sort models" });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    const controls = display.closest("label")!.parentElement;
    expect(controls).toHaveClass("items-start", "flex-wrap");
    expect(controls).not.toHaveClass("items-end");
    for (const select of [display, sort, effort]) {
      expect(select.closest("label")?.parentElement).toBe(controls);
      expect(select).toHaveClass("h-8", "min-w-0");
    }
    expect(effort.closest("label")).toHaveClass("w-64", "max-w-full");
    expect(screen.getByText(/Used by new threads when/)).toHaveClass(
      "break-words",
    );
    await waitFor(() => expect(effort).toHaveValue("xhigh"));
  });

  async function pointerMoveFirstToSecond() {
    const handle = await screen.findByRole("button", {
      name: "Drag order-a",
    });
    const start = handle.getBoundingClientRect();
    fireEvent.pointerDown(handle, {
      button: 0,
      isPrimary: true,
      pointerId: 1,
      clientX: start.x + 12,
      clientY: start.y + 12,
    });
    await waitFor(() => expect(handle).toHaveAttribute("aria-pressed", "true"));
    fireEvent.pointerMove(document, {
      pointerId: 1,
      clientX: start.x + 12,
      clientY: start.y + 72,
    });
    await screen.findByText(
      "Draggable item order-a was moved over droppable area order-b.",
    );
    return handle;
  }

  it("reorders by pointer, saves only router preferences and reloads the saved order", async () => {
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder();
    const handle = await pointerMoveFirstToSecond();
    expect(modelOrder()).toEqual(["order-a", "order-b", "order-c"]);
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();

    fireEvent.pointerUp(document, { pointerId: 1 });
    await waitFor(() => {
      expect(handle).not.toHaveAttribute("aria-pressed");
      expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]);
    });
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    // PointerSensor briefly suppresses clicks after release to avoid accidental
    // row actions. A normal later Save click must still use the owning IPC.
    await userEvent
      .setup({ delay: 55 })
      .click(screen.getByRole("button", { name: "Save order" }));
    await waitFor(() => {
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(
        1,
      );
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledWith(
        expect.objectContaining({
          id: plan.id,
          settingsConfig: expect.objectContaining({
            codexRouting: {
              ...plan.settingsConfig.codexRouting,
              modelOrder: ["order-b", "order-a", "order-c"],
              modelDisplayStyle: "provider-model",
            },
          }),
        }),
        plan,
      );
    });
    const expected = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(expected.settingsConfig.config).toMatch(/^model = "order-b"/m);
    expect(expected.settingsConfig.modelCatalog).toBeUndefined();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    expect(
      await screen.findByText(/Saved the display order for 3 models/),
    ).toBeInTheDocument();
    vi.mocked(providersApi.getAll).mockResolvedValue({
      [source.id]: source,
      [plan.id]: expected,
    });
    const reloaded = await providersApi.getAll("codex");
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor(Object.values(reloaded)));
    await waitFor(() =>
      expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
  });

  it("reorders through the real keyboard sensor without saving until requested", async () => {
    await renderModelOrder();
    const user = userEvent.setup();
    const handle = await screen.findByRole("button", {
      name: "Drag order-a",
    });
    handle.focus();
    await user.keyboard("[Space]");
    await waitFor(() => expect(handle).toHaveAttribute("aria-pressed", "true"));
    await user.keyboard("[ArrowDown]");
    await screen.findByText(
      "Draggable item order-a was moved over droppable area order-b.",
    );
    await user.keyboard("[Space]");
    await waitFor(() =>
      expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]),
    );
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Save order" })).toBeEnabled();
  });

  it("keeps route-owned provider blocks when ranking a later provider model to global rank one", async () => {
    const first: Provider = {
      id: "primary-provider",
      name: "Same provider label",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "a-one" }, { model: "a-two" }] },
      },
    };
    const second: Provider = {
      id: "secondary-provider",
      name: "Same provider label",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "b-one" }, { model: "b-two" }] },
      },
    };
    const base = createDraftRoutingPlan([first, second], [first, second]);
    const routePlans = [first, second].map((provider) =>
      withEnabledProviderRoute(base, provider),
    );
    const routes = routePlans.map((routePlan, index) => ({
      ...routePlan.settingsConfig.codexRouting.routes[0],
      id: "group-route-" + index,
    }));
    const plan = {
      ...base,
      settingsConfig: {
        ...base.settingsConfig,
        codexRouting: {
          ...base.settingsConfig.codexRouting,
          schemaVersion: 2,
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };
    await renderSavedCatalogWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [first, second, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "model-order",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    expect(modelOrder()).toEqual(["a-one", "a-two", "b-one", "b-two"]);
    await userEvent.click(
      screen.getByRole("button", { name: "Make b-two the favorite model" }),
    );
    expect(modelOrder()).toEqual(["a-one", "a-two", "b-two", "b-one"]);
    await userEvent.click(screen.getByRole("button", { name: "Save order" }));
    await waitFor(() =>
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledOnce(),
    );
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual([
      "a-one",
      "a-two",
      "b-two",
      "b-one",
    ]);
    expect(saved.settingsConfig.config).toMatch(/^model = "a-one"/m);
    expect(first.settingsConfig.modelCatalog.models).toEqual([
      { model: "a-one" },
      { model: "a-two" },
    ]);
    expect(second.settingsConfig.modelCatalog.models).toEqual([
      { model: "b-one" },
      { model: "b-two" },
    ]);
  });

  it("reconciles stale route references when saving model order after catalog changes", async () => {
    const { source, plan } = await renderModelOrder({
      models: [{ model: "order-a" }, { model: "order-b" }],
      routing: {
        routes: [
          {
            id: "stale-selection",
            targetProviderId: "drag-source",
            enabled: true,
            modelSelection: {
              mode: "include",
              models: ["order-a", "removed", "hidden"],
            },
            aliases: { fast: "order-a", stale: "removed" },
            authPolicy: { source: "provider_config" },
          },
        ],
        spawnAgentModels: ["order-a", "removed"],
      },
    });
    const sourceSnapshot = JSON.stringify(source);
    const user = userEvent.setup();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Model display" }),
      "model",
    );
    await user.click(screen.getByRole("button", { name: "Save order" }));

    await waitFor(() =>
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledOnce(),
    );
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(plan.id);
    expect(saved.settingsConfig.codexRouting.routes[0].modelSelection).toEqual({
      mode: "include",
      models: ["order-a"],
    });
    expect(saved.settingsConfig.codexRouting.routes[0].aliases).toEqual({
      fast: "order-a",
    });
    expect(saved.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "fast",
    ]);
    expect(
      projectCodexModelCatalog(
        saved,
        new Map([[source.id, source]]),
      ).models.map((model) => model.model),
    ).toEqual(["fast"]);
    expect(JSON.stringify(source)).toBe(sourceSnapshot);
  });

  it.each(["pointer", "keyboard"] as const)(
    "cancels an active %s drag without changing the draft or source",
    async (sensor) => {
      const { source, plan, snapshot } = await renderModelOrder();
      const user = userEvent.setup();
      let handle: HTMLElement;
      if (sensor === "pointer") {
        handle = await pointerMoveFirstToSecond();
        fireEvent.pointerCancel(document, { pointerId: 1 });
      } else {
        handle = await screen.findByRole("button", {
          name: "Drag order-a",
        });
        handle.focus();
        await user.keyboard("[Space][ArrowDown]");
        await screen.findByText(
          "Draggable item order-a was moved over droppable area order-b.",
        );
        await user.keyboard("[Escape]");
      }
      await waitFor(() => {
        expect(handle).not.toHaveAttribute("aria-pressed");
        expect(modelOrder()).toEqual(["order-a", "order-b", "order-c"]);
      });
      expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
      expect(providersApi.update).not.toHaveBeenCalled();
      expect(JSON.stringify({ source, plan })).toBe(snapshot);
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    },
  );

  it.each(["pointer", "keyboard"] as const)(
    "keeps Save disabled after a same-position %s drop",
    async (sensor) => {
      await renderModelOrder();
      const handle = await screen.findByRole("button", {
        name: "Drag order-a",
      });
      const user = userEvent.setup();
      if (sensor === "pointer") {
        const rect = handle.getBoundingClientRect();
        fireEvent.pointerDown(handle, {
          button: 0,
          isPrimary: true,
          pointerId: 1,
          clientX: rect.x + 12,
          clientY: rect.y + 12,
        });
      } else {
        handle.focus();
        await user.keyboard("[Space]");
      }
      await waitFor(() =>
        expect(handle).toHaveAttribute("aria-pressed", "true"),
      );
      if (sensor === "pointer") {
        fireEvent.pointerUp(document, { pointerId: 1 });
      } else {
        await user.keyboard("[Space]");
      }
      await waitFor(() => expect(handle).not.toHaveAttribute("aria-pressed"));
      expect(modelOrder()).toEqual(["order-a", "order-b", "order-c"]);
      expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
      expect(providersApi.update).not.toHaveBeenCalled();
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    },
  );

  it("retains a pointer-reordered draft after Save fails and retries the same order", async () => {
    const { source, plan, snapshot } = await renderModelOrder();
    vi.mocked(providersApi.updateCodexRouterIfUnchanged).mockRejectedValueOnce(
      new Error("test_source_save_rejected"),
    );
    await pointerMoveFirstToSecond();
    fireEvent.pointerUp(document, { pointerId: 1 });
    await waitFor(() =>
      expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]),
    );
    const user = userEvent.setup({ delay: 55 });
    await user.click(screen.getByRole("button", { name: "Save order" }));
    const failureMessage =
      "Failed to save model order:Operation failed. See the logs for details (error code: test_source_save_rejected).";
    expect(await screen.findByText(failureMessage)).toBeInTheDocument();
    expect(
      vi.mocked(toast.error).mock.calls.map(([message]) => message),
    ).toEqual([failureMessage]);
    expect(toast.success).not.toHaveBeenCalled();
    expect(toast.warning).not.toHaveBeenCalled();
    expect(
      screen.queryByText(/Saved the display order/),
    ).not.toBeInTheDocument();
    expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]);
    expect(screen.getByRole("button", { name: "Save order" })).toBeEnabled();
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
    const failedAttempt = vi.mocked(providersApi.updateCodexRouterIfUnchanged)
      .mock.calls[0];
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 3 models/);
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(2);
    expect(
      vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock.calls[1],
    ).toEqual(failedAttempt);
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    expect(
      screen.queryByText(/Failed to save model order/),
    ).not.toBeInTheDocument();
  });

  it("moves the last model to the first position through repeated keyboard moves", async () => {
    await renderModelOrder();
    const user = userEvent.setup();
    const handle = await screen.findByRole("button", {
      name: "Drag order-c",
    });
    handle.focus();
    await user.keyboard("[Space][ArrowUp]");
    await screen.findByText(
      "Draggable item order-c was moved over droppable area order-b.",
    );
    await user.keyboard("[ArrowUp]");
    await screen.findByText(
      "Draggable item order-c was moved over droppable area order-a.",
    );
    await user.keyboard("[Space]");
    await waitFor(() =>
      expect(modelOrder()).toEqual(["order-c", "order-a", "order-b"]),
    );
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Save order" })).toBeEnabled();
  });

  const tenModels = () =>
    "abcdefghij".split("").map((suffix) => ({
      model: `order-${suffix}`,
    }));

  it.each(["pointer", "keyboard"] as const)(
    "moves an available model into the ranked column through the real %s sensor",
    async (sensor) => {
      await renderModelOrder({ models: tenModels() });
      expect(
        within(
          screen.getByRole("region", { name: "Ranked models" }),
        ).getAllByRole("button", { name: /^Drag / }),
      ).toHaveLength(8);
      expect(
        within(
          screen.getByRole("region", { name: "Available models" }),
        ).getAllByRole("button", { name: /^Drag / }),
      ).toHaveLength(2);
      const handle = screen.getByRole("button", { name: "Drag order-i" });
      if (sensor === "pointer") {
        const from = handle.getBoundingClientRect();
        const to = screen
          .getByRole("button", { name: "Drag order-a" })
          .getBoundingClientRect();
        fireEvent.pointerDown(handle, {
          button: 0,
          isPrimary: true,
          pointerId: 1,
          clientX: from.x + 12,
          clientY: from.y + 12,
        });
        await waitFor(() =>
          expect(handle).toHaveAttribute("aria-pressed", "true"),
        );
        fireEvent.pointerMove(document, {
          pointerId: 1,
          clientX: to.x + 12,
          clientY: to.y + 12,
        });
        await screen.findByText(
          "Draggable item order-i was moved over droppable area order-a.",
        );
        fireEvent.pointerUp(document, { pointerId: 1 });
      } else {
        handle.focus();
        const user = userEvent.setup();
        await user.keyboard("[Space][ArrowLeft]");
        await screen.findByText(
          "Draggable item order-i was moved over droppable area order-a.",
        );
        await user.keyboard("[Space]");
      }
      await waitFor(() =>
        expect(modelOrder()).toEqual([
          "order-i",
          ...tenModels()
            .map((model) => model.model)
            .filter((id) => id !== "order-i"),
        ]),
      );
      expect(
        within(screen.getByRole("region", { name: "Available models" }))
          .getAllByRole("button", { name: /^Drag / })
          .map((button) => button.getAttribute("aria-label")),
      ).toEqual(["Drag order-h", "Drag order-j"]);
      expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
      expect(providersApi.update).not.toHaveBeenCalled();
    },
  );

  it("keeps ranks global under search and supports exact ranks and favorite without writing sources", async () => {
    const { source, plan, snapshot } = await renderModelOrder({
      models: tenModels(),
    });
    const user = userEvent.setup();
    await user.type(
      screen.getByRole("textbox", { name: "Search models or providers" }),
      "order-j",
    );
    expect(
      screen.getByText("1 results. Rank numbers remain global."),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("spinbutton", { name: "Rank for order-j" }),
    ).toHaveValue(10);
    fireEvent.change(
      screen.getByRole("spinbutton", { name: "Rank for order-j" }),
      { target: { value: "3" } },
    );
    await user.click(
      screen.getByRole("button", { name: "Move order-j to rank 3" }),
    );
    expect(
      screen.getByRole("spinbutton", { name: "Rank for order-j" }),
    ).toHaveValue(3);
    await user.click(
      screen.getByRole("button", { name: "Make order-j the favorite model" }),
    );
    expect(
      screen.getByRole("spinbutton", { name: "Rank for order-j" }),
    ).toHaveValue(1);
    expect(
      screen.getByRole("button", { name: "Make order-j the favorite model" }),
    ).toBeDisabled();
    await user.clear(
      screen.getByRole("textbox", { name: "Search models or providers" }),
    );
    expect(modelOrder()).toEqual([
      "order-j",
      ..."abcdefghi".split("").map((suffix) => `order-${suffix}`),
    ]);
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
  });

  it("commits a typed rank before Save order runs", async () => {
    const { plan } = await renderModelOrder({ models: tenModels() });
    const user = userEvent.setup();
    const save = screen.getByRole("button", { name: "Save order" });
    const rank = screen.getByRole("spinbutton", { name: "Rank for order-j" });
    expect(save).toBeDisabled();
    await user.clear(rank);
    await user.type(rank, "3");
    expect(rank).toHaveFocus();
    expect(save).toBeEnabled();
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    await user.click(save);
    await screen.findByText(/Saved the display order for 10 models/);
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledOnce();
    const [[saved, expected]] = vi.mocked(
      providersApi.updateCodexRouterIfUnchanged,
    ).mock.calls;
    expect(saved.id).toBe(plan.id);
    expect(expected).toEqual(plan);
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual([
      "order-a",
      "order-b",
      "order-j",
      ..."cdefghi".split("").map((suffix) => `order-${suffix}`),
    ]);
  });

  it("switches an alphabetical sort to custom when a model is moved manually", async () => {
    await renderModelOrder({
      models: [
        { model: "order-c" },
        { model: "order-a" },
        { model: "order-b" },
      ],
    });
    const user = userEvent.setup();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Sort models" }),
      "model",
    );
    expect(modelOrder()).toEqual(["order-a", "order-b", "order-c"]);
    await pointerMoveFirstToSecond();
    fireEvent.pointerUp(document, { pointerId: 1 });
    await waitFor(() =>
      expect(modelOrder()).toEqual(["order-b", "order-a", "order-c"]),
    );
    expect(screen.getByRole("combobox", { name: "Sort models" })).toHaveValue(
      "custom",
    );
  });

  it("saves display-only preferences without changing default model, effort, routes or source catalogs", async () => {
    const routing = {
      modelOrder: ["order-c", "order-a", "order-b"],
      defaultReasoningEffort: "high",
      officialAuth: { mode: "managed", accountId: "test-account" },
      customExtension: { keep: true },
    };
    const { source, plan, snapshot } = await renderModelOrder({
      routing,
      config: 'model = "order-a"\nmodel_reasoning_effort = "low"\n',
    });
    const user = userEvent.setup();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Model display" }),
      "model",
    );
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 3 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(plan.id);
    expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
    expect(saved.settingsConfig.codexRouting).toEqual({
      ...plan.settingsConfig.codexRouting,
      modelDisplayStyle: "model",
    });
    expect(saved.settingsConfig.modelCatalog).toBeUndefined();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
  });

  const reasoning = (
    efforts: CodexReasoningEffort[],
    defaultEffort: CodexReasoningEffort,
  ) => ({
    schemaVersion: 2 as const,
    supportStatus: "confirmed_supported" as const,
    controlKind: "graded" as const,
    supportedEfforts: efforts,
    defaultEffort,
    disableAllowed: false,
    upstream: {
      format: "string" as const,
      parameter: "reasoning_effort" as const,
    },
  });

  const modelUsage = (
    model: string,
    requestCount: number,
    providerName = "Drag Source",
  ): ModelStats => ({
    model,
    providerName,
    requestCount,
    totalTokens: requestCount * 100,
    totalCost: "0",
    avgCostPerRequest: "0",
  });

  it("syncs Codex history before querying usage and ranks all models by request count", async () => {
    const sync =
      createDeferred<Awaited<ReturnType<typeof usageApi.syncSessionUsage>>>();
    vi.mocked(usageApi.syncSessionUsage).mockReturnValueOnce(sync.promise);
    const stats = tenModels().map((model, index) =>
      modelUsage(model.model, index + 1),
    );
    vi.mocked(usageApi.getModelStats).mockResolvedValue(stats);
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder({
        models: tenModels(),
      });
    const user = userEvent.setup();
    expect(usageApi.getModelStats).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    expect(
      screen.getByRole("button", { name: "Querying usage..." }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    expect(usageApi.getModelStats).not.toHaveBeenCalled();
    await act(async () =>
      sync.resolve({
        imported: 10,
        skipped: 0,
        filesScanned: 1,
        suspectedDuplicates: 0,
        deferredFiles: 0,
        errors: [],
      }),
    );
    await screen.findByText(/usage history for 10 models/);
    expect(usageApi.getModelStats).toHaveBeenCalledWith(
      undefined,
      undefined,
      "codex",
    );
    expect(usageApi.getModelStats).toHaveBeenCalledWith();
    expect(usageApi.getModelStats).toHaveBeenCalledTimes(2);
    const expectedOrder = "jihgfedcba"
      .split("")
      .map((suffix) => `order-${suffix}`);
    expect(modelOrder()).toEqual(expectedOrder);
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 10 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual(expectedOrder);
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    expect(modelOrder()).toEqual(expectedOrder);
  });

  it("uses provider model history when Codex has no matching usage and re-queries on every click", async () => {
    vi.mocked(usageApi.getModelStats).mockImplementation(
      async (_start, _end, app) =>
        app === "codex"
          ? []
          : [
              modelUsage("order-c", 30),
              { ...modelUsage("order-b", 5), totalCost: "100" },
            ],
    );
    await renderModelOrder();
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await screen.findByText(/usage history for 2 models/);
    expect(modelOrder()).toEqual(["order-c", "order-b", "order-a"]);
    vi.mocked(usageApi.getModelStats).mockImplementation(
      async (_start, _end, app) =>
        app === "codex" ? [] : [modelUsage("wire-a", 100)],
    );
    await user.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await screen.findByText(/usage history for 1 models/);
    expect(modelOrder()[0]).toBe("order-a");
    expect(usageApi.syncSessionUsage).toHaveBeenCalledTimes(2);
    expect(usageApi.getModelStats).toHaveBeenCalledTimes(4);
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
  });

  it("does not change the order or save when both usage queries fail", async () => {
    vi.mocked(usageApi.getModelStats).mockRejectedValue(
      new Error("usage database unavailable"),
    );
    await renderModelOrder();
    await userEvent.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await screen.findByText(
      /Could not read usage history\. Model order was not changed:/,
    );
    expect(modelOrder()).toEqual(["order-a", "order-b", "order-c"]);
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(
      screen.getByRole("button", { name: "Apply recommendations" }),
    ).toBeEnabled();
  });

  it("uses available provider records and reports incomplete sync or Codex queries", async () => {
    vi.mocked(usageApi.syncSessionUsage).mockRejectedValue(
      new Error("sync unavailable"),
    );
    vi.mocked(usageApi.getModelStats).mockImplementation(
      async (_start, _end, app) => {
        if (app === "codex") throw new Error("Codex usage unavailable");
        return [modelUsage("order-c", 40)];
      },
    );
    await renderModelOrder();
    await userEvent.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await screen.findByText(/Some usage could not be refreshed/);
    expect(modelOrder()[0]).toBe("order-c");
    expect(screen.getByRole("button", { name: "Save order" })).toBeEnabled();
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
  });

  it("ignores a recommendation response after leaving the ordering page", async () => {
    const history = createDeferred<ModelStats[]>();
    vi.mocked(usageApi.getModelStats).mockReturnValue(history.promise);
    const { rendered } = await renderModelOrder();
    await userEvent.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await waitFor(() =>
      expect(usageApi.getModelStats).toHaveBeenCalledTimes(2),
    );
    rendered.unmount();
    await renderModelOrder({
      models: [{ model: "order-new" }, { model: "order-other" }],
    });
    await act(async () => history.resolve([modelUsage("order-c", 100)]));
    expect(modelOrder()).toEqual(["order-new", "order-other"]);
    expect(
      screen.queryByText(/Recommendations applied from usage/),
    ).not.toBeInTheDocument();
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
  });

  it("restores latest-first defaults without a saved custom order and projects the saved ranks", async () => {
    const models = [
      { model: "gpt-5.6-luna-sublyx", upstreamModel: "gpt-5.6-luna" },
      { model: "gpt-6-astra-sublyx", upstreamModel: "gpt-6-astra" },
      { model: "gpt-6.1-sol-sublyx", upstreamModel: "gpt-6.1-sol" },
    ];
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder({
        models,
        config: 'model = "gpt-5.6-luna-sublyx"\n',
      });
    expect(
      screen.getByRole("button", { name: "Restore default" }),
    ).toBeEnabled();
    await userEvent.click(
      screen.getByRole("button", { name: "Restore default" }),
    );
    await screen.findByText(/Restored newest-first model order/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    const expected = [
      "gpt-6.1-sol-sublyx",
      "gpt-6-astra-sublyx",
      "gpt-5.6-luna-sublyx",
    ];
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual(expected);
    expect(saved.settingsConfig.config).toBe('model = "gpt-6.1-sol-sublyx"\n');
    expect(saved.settingsConfig.codexRouting.routes).toEqual(
      plan.settingsConfig.codexRouting.routes,
    );
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledOnce();
    expect(
      providersApi.inspectCodexMultiRouterProjection,
    ).not.toHaveBeenCalled();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    expect(
      screen
        .getAllByRole("button", { name: /^Drag / })
        .map((button) => button.getAttribute("aria-label")?.slice(5)),
    ).toEqual(expected);
    expect(
      screen.getByRole("button", { name: "Restore default" }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it("keeps Extra high when resetting the remaining order leaves Sol first", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      modelReasoningResolution(model, ["medium", "high", "xhigh"]),
    );
    await renderModelOrder({
      models: [
        { model: "gpt-5.6-luna-sublyx", upstreamModel: "gpt-5.6-luna" },
        { model: "gpt-6-astra-sublyx", upstreamModel: "gpt-6-astra" },
        { model: "gpt-6.1-sol-sublyx", upstreamModel: "gpt-6.1-sol" },
      ],
      routing: {
        modelOrder: [
          "gpt-6.1-sol-sublyx",
          "gpt-5.6-luna-sublyx",
          "gpt-6-astra-sublyx",
        ],
        defaultReasoningEffort: "xhigh",
      },
    });
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", {
          name: "Top model default effort",
        }),
      ).toHaveValue("xhigh"),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Restore default" }),
    );
    await screen.findByText(/Restored newest-first model order/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
      "xhigh",
    );
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual([
      "gpt-6.1-sol-sublyx",
      "gpt-6-astra-sublyx",
      "gpt-5.6-luna-sublyx",
    ]);
  });

  it("leaves alphabetical view mode when restoring newest-first defaults", async () => {
    await renderModelOrder({
      models: [
        { model: "gpt-5.6-luna-sublyx", upstreamModel: "gpt-5.6-luna" },
        { model: "gpt-6.1-sol-sublyx", upstreamModel: "gpt-6.1-sol" },
      ],
    });
    const user = userEvent.setup();
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Sort models" }),
      "model",
    );
    await user.click(screen.getByRole("button", { name: "Restore default" }));
    await screen.findByText(/Restored newest-first model order/);
    expect(screen.getByRole("combobox", { name: "Sort models" })).toHaveValue(
      "custom",
    );
    expect(modelOrder()).toEqual(["gpt-6.1-sol-sublyx", "gpt-5.6-luna-sublyx"]);
  });

  it("retains Extra high when reset replaces a Sol alias with the same provider's canonical model", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      modelReasoningResolution(model, ["medium", "high", "xhigh"]),
    );
    const { source, elementFor, rendered } = await renderModelOrder({
      models: [
        { model: "gpt-5.6-luna", upstreamModel: "gpt-5.6-luna" },
        { model: "gpt-6.1-sol", upstreamModel: "gpt-6.1-sol" },
        { model: "gpt-6.1-sol-sublyx", upstreamModel: "gpt-6.1-sol" },
      ],
      routing: {
        modelOrder: ["gpt-6.1-sol-sublyx", "gpt-5.6-luna", "gpt-6.1-sol"],
        defaultReasoningEffort: "xhigh",
      },
    });
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("xhigh"),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Restore default" }),
    );
    await screen.findByText(/Restored newest-first model order/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting).toMatchObject({
      modelOrder: ["gpt-6.1-sol", "gpt-6.1-sol-sublyx", "gpt-5.6-luna"],
      defaultReasoningEffort: "xhigh",
    });
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("xhigh"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it("applies recommendations across both columns, saves once to the router and remounts the adapted preferences", async () => {
    const models = tenModels().map((model) => ({
      ...model,
      ...(model.model === "order-i" ? { displayName: "Coding assistant" } : {}),
      ...(model.model === "order-j"
        ? {
            displayName: "Codex coding assistant",
            contextWindow: 262144,
            reasoning: reasoning(["low", "high"], "low"),
          }
        : {}),
    }));
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder({
        models,
        routing: { customExtension: { keep: true } },
        config: 'model = "order-a"\nmodel_reasoning_effort = "high"\n',
      });
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Apply recommendations" }),
    );
    await screen.findByText(/No matching usage history/);
    const expectedOrder = [
      "order-j",
      "order-i",
      ..."abcdefgh".split("").map((suffix) => `order-${suffix}`),
    ];
    expect(modelOrder()).toEqual(expectedOrder);
    expect(
      within(screen.getByRole("region", { name: "Ranked models" }))
        .getAllByRole("button", { name: /^Drag / })
        .map((button) => button.getAttribute("aria-label")?.slice(5)),
    ).toEqual(expectedOrder.slice(0, 8));
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(screen.getByRole("combobox", { name: "Sort models" })).toHaveValue(
      "custom",
    );
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("low"),
    );
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 10 models/);
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(plan.id);
    expect(saved.settingsConfig.codexRouting).toEqual({
      ...plan.settingsConfig.codexRouting,
      modelOrder: expectedOrder,
      modelDisplayStyle: "provider-model",
      defaultReasoningEffort: "low",
    });
    expect(saved.settingsConfig.config).toBe('model = "order-j"\n');
    expect(saved.settingsConfig.modelCatalog).toBeUndefined();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    expect(modelOrder()).toEqual(expectedOrder);
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("low"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
  });

  it("trusts resolved selectable efforts without reinterpreting source labels", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) => {
      const resolution = modelReasoningResolution(
        model,
        ["low", "xhigh", "max"],
        "xhigh",
      );
      return {
        ...resolution,
        resolved: { ...resolution.resolved, source: "sublyx" },
      };
    });
    await renderModelOrder({
      models: [{ model: "non-gpt-model" }],
      config: 'model = "non-gpt-model"\n',
    });

    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort)
          .getAllByRole("option")
          .map((option) => option.getAttribute("value")),
      ).toEqual(["low", "xhigh", "max"]),
    );
  });

  it("offers only declared effort tiers and resets to the newly first models declared default", async () => {
    const { plan, elementFor, rendered, source } = await renderModelOrder({
      models: [
        { model: "order-a", reasoning: reasoning(["low", "high"], "low") },
        { model: "order-b", reasoning: reasoning(["high"], "high") },
      ],
      routing: {
        modelOrder: ["order-b", "order-a"],
        defaultReasoningEffort: "high",
      },
      config: 'model = "order-b"\nmodel_reasoning_effort = "high"\n',
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort)
          .getAllByRole("option")
          .map((option) => option.textContent),
      ).toEqual(["high"]),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    await userEvent.click(
      screen.getByRole("button", { name: "Restore default" }),
    );
    await screen.findByText(/Restored newest-first model order/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(plan.id);
    expect(saved.settingsConfig.codexRouting).toMatchObject({
      modelOrder: ["order-a", "order-b"],
      defaultReasoningEffort: "low",
    });
    expect(saved.settingsConfig.config).toMatch(/^model = "order-a"/m);
    expect(saved.settingsConfig.config).not.toMatch(
      /^model_reasoning_effort\s*=/m,
    );
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("low"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it("persists a declared effort-only change without reordering or rewriting the config default", async () => {
    const { plan } = await renderModelOrder({
      models: [
        { model: "order-a", reasoning: reasoning(["low", "high"], "low") },
      ],
      config: 'model = "order-a"\n',
    });
    const user = userEvent.setup();
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toBeEnabled(),
    );
    await user.selectOptions(
      screen.getByRole("combobox", { name: "Top model default effort" }),
      "high",
    );
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 1 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
    expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
      "high",
    );
    expect(saved.settingsConfig.codexRouting.modelOrder).toBeUndefined();
  });

  it("requires saving a no-default high fallback before treating it as the active picker preference", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) => {
      const resolution = modelReasoningResolution(model, [
        "max",
        "low",
        "high",
      ]);
      return {
        ...resolution,
        resolved: { ...resolution.resolved, providerDefaultEffort: null },
      };
    });
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder({
        models: [{ model: "order-a" }],
        config: 'model = "order-a"\nmodel_reasoning_effort = "max"\n',
      });
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("high"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeEnabled();
    expect(providersApi.updateCodexRouterIfUnchanged).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 1 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
      "high",
    );
    expect(saved.settingsConfig.codexRouting.modelOrder).toBeUndefined();
    expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
    expect(saved.settingsConfig.modelCatalog).toBeUndefined();
    expect(
      providersApi.inspectCodexMultiRouterProjection,
    ).not.toHaveBeenCalled();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("high"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it.each([
    {
      name: "uses high when no provider default is declared even if max is listed first",
      efforts: ["max", "low", "high"],
      providerDefault: null,
      savedDefault: undefined,
      expected: "high",
    },
    {
      name: "preserves the provider-declared default ahead of the high fallback",
      efforts: ["max", "low", "high"],
      providerDefault: "low",
      savedDefault: undefined,
      expected: "low",
    },
    {
      name: "preserves an explicit saved max override instead of silently lowering it",
      efforts: ["max", "low", "high"],
      providerDefault: "low",
      savedDefault: "max",
      expected: "max",
    },
    {
      name: "does not invent high when the current provider does not support it",
      efforts: ["minimal", "medium"],
      providerDefault: null,
      savedDefault: undefined,
      expected: "minimal",
    },
  ] as const)(
    "$name through model-order save and reload",
    async ({ efforts, providerDefault, savedDefault, expected }) => {
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockImplementation(async (_settings, _provider, model) => {
        const resolution = modelReasoningResolution(model, [...efforts]);
        return {
          ...resolution,
          resolved: {
            ...resolution.resolved,
            providerDefaultEffort: providerDefault,
          },
        };
      });
      const { source, plan, snapshot, elementFor, rendered } =
        await renderModelOrder({
          models: [{ model: "order-a" }, { model: "order-b" }],
          routing: savedDefault
            ? { defaultReasoningEffort: savedDefault }
            : undefined,
          config: 'model = "order-a"\nmodel_reasoning_effort = "max"\n',
        });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      await waitFor(() => expect(effort).toHaveValue(expected));
      expect(
        within(effort)
          .getAllByRole("option")
          .map((option) => option.getAttribute("value")),
      ).toEqual(efforts);
      const user = userEvent.setup();
      await user.click(
        screen.getByRole("button", { name: "Make order-b the favorite model" }),
      );
      await waitFor(() => expect(effort).toHaveValue(expected));
      await user.click(screen.getByRole("button", { name: "Save order" }));
      await screen.findByText(/Saved the display order for 2 models/);
      const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
        .calls[0][0];
      expect(saved.settingsConfig.codexRouting).toMatchObject({
        modelOrder: ["order-b", "order-a"],
        defaultReasoningEffort: expected,
      });
      expect(saved.settingsConfig.config).toBe('model = "order-b"\n');
      expect(saved.settingsConfig.modelCatalog).toBeUndefined();
      expect(JSON.stringify({ source, plan })).toBe(snapshot);
      rendered.unmount();
      await renderSavedCatalogWorkspace(elementFor([source, saved]));
      await waitFor(() =>
        expect(
          screen.getByRole("combobox", { name: "Top model default effort" }),
        ).toHaveValue(expected),
      );
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    },
  );

  it.each([
    "catalog product setting",
    "capability orchestration",
    "resolved metadata",
  ] as const)(
    "uses canonical selectable efforts including Ultra from %s and persists it on save/reload",
    async (kind) => {
      const nativeEfforts: CodexReasoningEffort[] = [
        "low",
        "medium",
        "high",
        "xhigh",
        "max",
      ];
      const declared = {
        ...reasoning(nativeEfforts, "high"),
        ...(kind === "capability orchestration"
          ? { codexUltraOrchestration: { enabled: true } }
          : {}),
      };
      const selectableEfforts: CodexReasoningEffort[] = [
        ...nativeEfforts,
        "ultra",
      ];
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockImplementation(async (_settings, _provider, model) => {
        const resolution = modelReasoningResolution(
          model,
          selectableEfforts,
          "high",
        );
        return {
          ...resolution,
          capability: declared,
          resolved: {
            ...resolution.resolved,
            providerAcceptedEfforts: nativeEfforts,
            codexUltraOrchestrationEnabled: true,
            effortMap: { ultra: "max" },
          },
        };
      });
      const { source, plan, snapshot, rendered, elementFor } =
        await renderModelOrder({
          models: [
            {
              model: "order-a",
              ...(kind !== "resolved metadata" ? { reasoning: declared } : {}),
              ...(kind === "catalog product setting"
                ? {
                    codexUltra: {
                      enabled: true,
                      providerEffort: "max" as const,
                    },
                  }
                : {}),
            },
          ],
          routing: { defaultReasoningEffort: "high" },
          config: 'model = "order-a"\n',
        });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      await waitFor(() =>
        expect(
          within(effort).queryByRole("option", { name: "ultra" }),
        ).toBeInTheDocument(),
      );
      expect(
        within(effort)
          .getAllByRole("option")
          .map((option) => option.getAttribute("value")),
      ).toEqual(selectableEfforts);
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).toHaveBeenCalledWith(
        { ...source.settingsConfig, providerName: source.name },
        source.id,
        "order-a",
      );
      expect(effort).toHaveValue("high");
      const user = userEvent.setup();
      await user.selectOptions(effort, "ultra");
      await user.click(screen.getByRole("button", { name: "Save order" }));
      await screen.findByText(/Saved the display order for 1 models/);
      const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
        .calls[0][0];
      expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
        "ultra",
      );
      expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
      expect(saved.settingsConfig.modelCatalog).toBeUndefined();
      expect(JSON.stringify({ source, plan })).toBe(snapshot);
      rendered.unmount();
      await renderSavedCatalogWorkspace(elementFor([source, saved]));
      await waitFor(() =>
        expect(
          screen.getByRole("combobox", { name: "Top model default effort" }),
        ).toHaveValue("ultra"),
      );
      expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    },
  );

  it("keeps the main-model native none disable path selectable and preserves it on save/reload", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) => {
      const resolution = modelReasoningResolution(
        model,
        ["minimal", "high", "max"],
        "high",
      );
      return {
        ...resolution,
        resolved: {
          ...resolution.resolved,
          providerAcceptedEfforts: ["none", "minimal", "high", "max"],
          disableAllowed: true,
        },
      };
    });
    const { source, plan, rendered, elementFor } = await renderModelOrder({
      models: [
        {
          model: "order-a",
          reasoning: {
            ...reasoning(["none", "minimal", "high", "max"], "high"),
            disableAllowed: true,
          },
        },
      ],
      config: 'model = "order-a"\n',
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("high"));
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["none", "minimal", "high", "max"]);
    const user = userEvent.setup();
    await user.selectOptions(effort, "none");
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 1 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
      "none",
    );
    expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("none"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it.each([
    "disable flag without native none",
    "native none without disable flag",
  ] as const)(
    "does not invent the main-model none option for %s",
    async (kind) => {
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockImplementation(async (_settings, _provider, model) => {
        const resolution = modelReasoningResolution(
          model,
          ["high", "max"],
          "high",
        );
        return {
          ...resolution,
          resolved: {
            ...resolution.resolved,
            providerAcceptedEfforts:
              kind === "native none without disable flag"
                ? ["none", "high", "max"]
                : ["high", "max"],
            disableAllowed: kind === "disable flag without native none",
          },
        };
      });
      await renderModelOrder({ models: [{ model: "order-a" }] });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      await waitFor(() => expect(effort).toHaveValue("high"));
      expect(
        within(effort).queryByRole("option", { name: "none" }),
      ).not.toBeInTheDocument();
    },
  );

  it("gates Ultra to Sub-Agent v2 and refreshes the selectable levels when the plan version changes", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      modelReasoningResolution(model, ["high", "max", "ultra"], "high"),
    );
    const { source, plan, rendered, elementFor } = await renderModelOrder({
      models: [
        {
          model: "order-a",
          reasoning: reasoning(["high", "max"], "high"),
          codexUltra: { enabled: true, providerEffort: "max" },
        },
      ],
      routing: { subagentVersion: "v1" },
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("high"));
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["high", "max"]);
    const nextPlan = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          subagentVersion: "v2",
        },
      },
    };
    await rendered.rerenderSavedCatalogWorkspace(
      elementFor([source, nextPlan]),
    );
    await waitFor(() =>
      expect(
        within(
          screen.getByRole("combobox", { name: "Top model default effort" }),
        ).queryByRole("option", { name: "ultra" }),
      ).toBeInTheDocument(),
    );
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledTimes(2);
  });

  it("refreshes reasoning from current source settings instead of retaining a stale declared snapshot", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (settings, _provider, model) => {
      const ultraEnabled = readIncludedCodexModelCatalog({
        settingsConfig: settings,
      }).models.find((entry) => entry.model === model)?.codexUltra?.enabled;
      return modelReasoningResolution(
        model,
        ultraEnabled ? ["high", "max", "ultra"] : ["high", "max"],
        "high",
      );
    });
    const { source, plan, rendered, elementFor } = await renderModelOrder({
      models: [
        {
          model: "order-a",
          reasoning: reasoning(["high", "max"], "high"),
          codexUltra: { enabled: false },
        },
      ],
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("high"));
    expect(
      within(effort).queryByRole("option", { name: "ultra" }),
    ).not.toBeInTheDocument();
    const nextSource = {
      ...source,
      settingsConfig: {
        ...source.settingsConfig,
        modelCatalog: {
          ...source.settingsConfig.modelCatalog,
          models: [
            {
              ...source.settingsConfig.modelCatalog.models[0],
              codexUltra: { enabled: true, providerEffort: "max" },
            },
          ],
        },
      },
    };
    await rendered.rerenderSavedCatalogWorkspace(
      elementFor([nextSource, plan]),
    );
    await waitFor(() =>
      expect(
        within(
          screen.getByRole("combobox", { name: "Top model default effort" }),
        ).queryByRole("option", { name: "ultra" }),
      ).toBeInTheDocument(),
    );
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenLastCalledWith(
      { ...nextSource.settingsConfig, providerName: nextSource.name },
      nextSource.id,
      "order-a",
    );
    const disabledSource = {
      ...nextSource,
      settingsConfig: {
        ...nextSource.settingsConfig,
        modelCatalog: {
          ...nextSource.settingsConfig.modelCatalog,
          models: [
            {
              ...nextSource.settingsConfig.modelCatalog.models[0],
              codexUltra: { enabled: false },
            },
          ],
        },
      },
    };
    await rendered.rerenderSavedCatalogWorkspace(
      elementFor([disabledSource, plan]),
    );
    // A saved catalog refresh temporarily unmounts the previous controls.
    // Wait for the replacement options before asserting which efforts it exposes.
    await waitFor(() =>
      expect(
        within(
          screen.getByRole("combobox", { name: "Top model default effort" }),
        ).getByRole("option", { name: "max" }),
      ).toBeInTheDocument(),
    );
    expect(
      within(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).queryByRole("option", { name: "ultra" }),
    ).not.toBeInTheDocument();
  });

  it("uses the route's canonical public source row instead of borrowing a shared wire identity from an earlier provider", async () => {
    const first: Provider = {
      id: "first-source",
      name: "First Source",
      settingsConfig: { modelCatalog: { models: [{ model: "shared-wire" }] } },
    };
    const second: Provider = {
      id: "second-source",
      name: "Second Source",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "public-sol",
              upstreamModel: "shared-wire",
              codexUltra: { enabled: true, providerEffort: "max" },
            },
          ],
        },
      },
    };
    const providers = [first, second];
    const draft = createDraftRoutingPlan(providers, providers);
    const plan = {
      ...draft,
      settingsConfig: {
        ...draft.settingsConfig,
        codexRouting: {
          ...draft.settingsConfig.codexRouting,
          modelOrder: ["sol-relay", "shared-wire"],
          routes: [second, first].map((provider, index) =>
            serializeCodexRouteV2(
              normalizeCodexRouteForSave(
                {
                  label: provider.name,
                  enabled: true,
                  targetProviderId: provider.id,
                  modelSelection: { mode: "all" },
                  ...(provider.id === second.id
                    ? { aliases: { "sol-relay": "public-sol" } }
                    : {}),
                  upstream: { auth: { source: "provider_config" } },
                },
                index,
                new Set<string>(),
              ),
              index,
            ),
          ),
        },
      },
    };
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, providerId, model) =>
      modelReasoningResolution(
        model,
        providerId === second.id && model === "public-sol"
          ? ["high", "max", "ultra"]
          : ["low"],
        providerId === second.id && model === "public-sol" ? "high" : "low",
      ),
    );
    await renderSavedCatalogWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [...providers, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "model-order",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    expect(modelOrder()[0]).toBe("sol-relay");
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort).queryByRole("option", { name: "ultra" }),
      ).toBeInTheDocument(),
    );
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledWith(
      { ...second.settingsConfig, providerName: second.name },
      second.id,
      "public-sol",
    );
    expect(
      within(effort).queryByRole("option", { name: "low" }),
    ).not.toBeInTheDocument();
  });

  it("uses the canonical provider-wide legacy capability result without inferring tiers locally", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) => ({
      ...modelReasoningResolution(model, ["high", "max"], "high"),
      source: "provider",
    }));
    const { source } = await renderModelOrder({
      models: [{ model: "custom-model" }],
      sourceSettings: { reasoning: reasoning(["high", "max"], "high") },
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("high"));
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["high", "max"]);
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledWith(
      { ...source.settingsConfig, providerName: source.name },
      source.id,
      "custom-model",
    );
  });

  it("does not expose unvalidated raw declared levels when canonical capability resolution is unknown", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      modelReasoningResolution(model),
    );
    await renderModelOrder({
      models: [
        { model: "order-a", reasoning: reasoning(["high", "max"], "high") },
      ],
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort).getByRole("option", { selected: true }),
      ).toHaveTextContent("Unknown until provider metadata is available"),
    );
    expect(effort).toBeDisabled();
    expect(
      within(effort).queryByRole("option", { name: "max" }),
    ).not.toBeInTheDocument();
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledTimes(1);
  });

  it("uses resolved levels rather than unioning stale native tiers or inventing an unusable Ultra path", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      modelReasoningResolution(model, ["high"], "high"),
    );
    await renderModelOrder({
      models: [
        {
          model: "order-a",
          reasoning: reasoning(["high", "max"], "max"),
          codexUltra: { enabled: true, providerEffort: "max" },
        },
      ],
    });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("high"));
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["high"]);
  });

  it("passes name-only provider platform context to the canonical resolver without persisting it", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (settings, _provider, model) =>
      modelReasoningResolution(
        model,
        settings.providerName === "OpenRouter"
          ? ["medium", "high"]
          : ["max", "ultra"],
        settings.providerName === "OpenRouter" ? "medium" : "max",
      ),
    );
    const { source, plan, snapshot, rendered, elementFor } =
      await renderModelOrder({
        sourceName: "OpenRouter",
        models: [{ model: "gpt-6.1-sol" }],
      });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue("medium"));
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledWith(
      { ...source.settingsConfig, providerName: "OpenRouter" },
      source.id,
      "gpt-6.1-sol",
    );
    expect(
      within(effort).queryByRole("option", { name: "ultra" }),
    ).not.toBeInTheDocument();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    const renamedSource = { ...source, name: "Unknown Platform" };
    await rendered.rerenderSavedCatalogWorkspace(
      elementFor([renamedSource, plan]),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("max"),
    );
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenLastCalledWith(
      { ...source.settingsConfig, providerName: "Unknown Platform" },
      source.id,
      "gpt-6.1-sol",
    );
  });

  it.each([
    "legacy transport metadata",
    "inherited negative fallback",
  ] as const)(
    "resolves %s without crashing or suppressing canonical model capability",
    async (kind) => {
      const expectedEfforts: CodexReasoningEffort[] =
        kind === "inherited negative fallback" ? ["medium", "high"] : [];
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockImplementation(async (_settings, _provider, model) =>
        modelReasoningResolution(model, expectedEfforts, "medium"),
      );
      await renderModelOrder({
        models: [{ model: "custom-model" }],
        sourceSettings:
          kind === "inherited negative fallback"
            ? {
                reasoning: {
                  ...reasoning([], "high"),
                  supportStatus: "confirmed_unsupported",
                  controlKind: "none",
                },
              }
            : { codexChatReasoning: { enabled: true, effort: "high" } },
      });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      if (expectedEfforts.length) {
        await waitFor(() => expect(effort).toHaveValue("medium"));
        expect(
          within(effort)
            .getAllByRole("option")
            .map((option) => option.getAttribute("value")),
        ).toEqual(expectedEfforts);
      } else {
        await waitFor(() =>
          expect(
            within(effort).getByRole("option", { selected: true }),
          ).toHaveTextContent("Unknown until provider metadata is available"),
        );
        expect(effort).toBeDisabled();
      }
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).toHaveBeenCalledTimes(1);
    },
  );

  it("shows a selected placeholder instead of a blank value for unknown reasoning", async () => {
    await renderModelOrder({ models: [{ model: "order-a" }] });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort).getByRole("option", { selected: true }),
      ).toHaveTextContent("Unknown until provider metadata is available"),
    );
    expect(effort).toHaveValue("");
    expect(effort).toBeDisabled();
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it("resolves the Sol wire model, saves Extra high, and restores it on remount", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      model === "gpt-6.1-sol"
        ? modelReasoningResolution(model, [
            "none",
            "low",
            "medium",
            "high",
            "xhigh",
          ])
        : modelReasoningResolution(model),
    );
    const { source, plan, snapshot, elementFor, rendered } =
      await renderModelOrder({
        models: [
          {
            model: "gpt-6.1-sol-sublyx",
            upstreamModel: "gpt-6.1-sol",
            displayName: "[Subly] gpt-6.1-sol",
          },
        ],
        config: 'model = "gpt-6.1-sol-sublyx"\n',
      });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toBeEnabled());
    expect(effort).toHaveValue("medium");
    expect(
      within(effort).getByRole("option", { name: "Extra high (xhigh)" }),
    ).toHaveValue("xhigh");
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledWith(
      { ...source.settingsConfig, providerName: source.name },
      source.id,
      "gpt-6.1-sol",
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
    const user = userEvent.setup();
    await user.selectOptions(effort, "xhigh");
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 1 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(plan.id);
    expect(saved.settingsConfig.codexRouting.defaultReasoningEffort).toBe(
      "xhigh",
    );
    expect(saved.settingsConfig.config).toBe(plan.settingsConfig.config);
    expect(saved.settingsConfig.modelCatalog).toBeUndefined();
    expect(JSON.stringify({ source, plan })).toBe(snapshot);
    rendered.unmount();
    await renderSavedCatalogWorkspace(elementFor([source, saved]));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Top model default effort" }),
      ).toHaveValue("xhigh"),
    );
    expect(screen.getByRole("button", { name: "Save order" })).toBeDisabled();
  });

  it("saves Sol as the favorite with Extra high after moving it above Luna", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      ["gpt-5.6-luna", "gpt-6.1-sol"].includes(model)
        ? modelReasoningResolution(model, ["low", "medium", "high", "xhigh"])
        : modelReasoningResolution(model),
    );
    await renderModelOrder({
      models: [
        { model: "gpt-5.6-luna-sublyx", upstreamModel: "gpt-5.6-luna" },
        { model: "gpt-6.1-sol-sublyx", upstreamModel: "gpt-6.1-sol" },
      ],
      config:
        'model = "gpt-5.6-luna-sublyx"\nmodel_reasoning_effort = "high"\n',
    });
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", {
        name: "Make gpt-6.1-sol-sublyx the favorite model",
      }),
    );
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toBeEnabled());
    await user.selectOptions(effort, "xhigh");
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 2 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.settingsConfig.codexRouting).toMatchObject({
      modelOrder: ["gpt-6.1-sol-sublyx", "gpt-5.6-luna-sublyx"],
      defaultReasoningEffort: "xhigh",
    });
    expect(saved.settingsConfig.config).toBe('model = "gpt-6.1-sol-sublyx"\n');
  });

  it("ignores a stale Sol capability response after a different model becomes first", async () => {
    const sol = createDeferred<CodexModelReasoningResolution>();
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) =>
      model === "gpt-6.1-sol" ? sol.promise : modelReasoningResolution(model),
    );
    await renderModelOrder({
      models: [{ model: "gpt-6.1-sol" }, { model: "order-b" }],
      routing: { defaultReasoningEffort: "xhigh" },
    });
    await waitFor(() =>
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).toHaveBeenCalled(),
    );
    await userEvent.click(
      screen.getByRole("button", {
        name: "Make order-b the favorite model",
      }),
    );
    await act(async () =>
      sol.resolve(modelReasoningResolution("gpt-6.1-sol", ["medium", "xhigh"])),
    );
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() => expect(effort).toHaveValue(""));
    expect(effort).toBeDisabled();
    expect(
      within(effort).queryByRole("option", { name: "Extra high (xhigh)" }),
    ).not.toBeInTheDocument();
  });

  it.each(["provider", "detection"] as const)(
    "resolves current canonical capability instead of suppressing stale %s on/off metadata",
    async (source) => {
      vi.mocked(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).mockImplementation(async (_settings, _provider, model) =>
        modelReasoningResolution(model, ["medium", "high"], "high"),
      );
      await renderModelOrder({
        models: [
          {
            model: "automatic-model",
            reasoning: {
              ...reasoning([], "high"),
              defaultEffort: undefined,
              controlKind: "boolean",
              source,
              upstream: { format: "boolean", parameter: "reasoning.enabled" },
            },
          },
        ],
      });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      await waitFor(() => expect(effort).toHaveValue("high"));
      expect(
        within(effort)
          .getAllByRole("option")
          .map((option) => option.getAttribute("value")),
      ).toEqual(["medium", "high"]);
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).toHaveBeenCalledTimes(1);
    },
  );

  it.each([
    [
      "boolean",
      "confirmed_supported",
      true,
      "On/off reasoning (no effort levels)",
    ],
    [
      "boolean",
      "confirmed_supported",
      false,
      "Reasoning always on (no effort levels)",
    ],
    [
      "budget",
      "confirmed_supported",
      false,
      "Token-budget reasoning (no effort levels)",
    ],
    [
      "none",
      "confirmed_supported",
      false,
      "Reasoning supported (no adjustable levels)",
    ],
    ["none", "confirmed_unsupported", false, "Reasoning is not supported"],
  ] as const)(
    "explains %s reasoning with %s support instead of displaying unknown metadata",
    async (controlKind, supportStatus, disableAllowed, label) => {
      await renderModelOrder({
        models: [
          {
            model: "xiaomi/mimo-v2.6-flash",
            reasoning: {
              ...reasoning([], "high"),
              defaultEffort: undefined,
              controlKind,
              supportStatus,
              disableAllowed,
              source: "user",
              upstream: { format: "none", parameter: "none" },
            },
          },
        ],
      });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      expect(effort).toBeDisabled();
      expect(
        within(effort).getByRole("option", { selected: true }),
      ).toHaveTextContent(label);
      expect(within(effort).getAllByRole("option")).toHaveLength(1);
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).not.toHaveBeenCalled();
    },
  );

  it("shows a resolved automatic on/off control without inventing native effort tiers", async () => {
    vi.mocked(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).mockImplementation(async (_settings, _provider, model) => ({
      ...modelReasoningResolution(model),
      source: "detection",
      capability: {
        schemaVersion: 2,
        supportStatus: "confirmed_supported",
        controlKind: "boolean",
        supportedEfforts: [],
        disableAllowed: true,
        upstream: { format: "boolean", parameter: "reasoning.enabled" },
      },
      resolved: {
        ...modelReasoningResolution(model).resolved,
        supportKind: "boolean_only",
        disableAllowed: true,
      },
    }));
    await renderModelOrder({ models: [{ model: "xiaomi/mimo-v2.6-flash" }] });
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    await waitFor(() =>
      expect(
        within(effort).getByRole("option", { selected: true }),
      ).toHaveTextContent("On/off reasoning (no effort levels)"),
    );
    expect(effort).toBeDisabled();
    expect(within(effort).getAllByRole("option")).toHaveLength(1);
    expect(
      codexSubagentV2Api.resolveModelReasoningCapability,
    ).toHaveBeenCalledTimes(1);
  });

  it.each(["confirmed_unsupported", "boolean", "empty"] as const)(
    "does not override an explicit %s declaration with inferred tiers",
    async (kind) => {
      const declared = {
        ...reasoning(["low", "high"], "low"),
        ...(kind === "confirmed_unsupported"
          ? { supportStatus: "confirmed_unsupported" as const }
          : kind === "boolean"
            ? { controlKind: "boolean" as const }
            : { supportedEfforts: [] }),
      };
      await renderModelOrder({
        models: [{ model: "gpt-6.1-sol", reasoning: declared }],
      });
      const effort = screen.getByRole("combobox", {
        name: "Top model default effort",
      });
      expect(effort).toBeDisabled();
      expect(effort).toHaveValue("");
      expect(
        codexSubagentV2Api.resolveModelReasoningCapability,
      ).not.toHaveBeenCalled();
    },
  );

  it("clears an old preference when reordering to a model with unknown reasoning instead of inventing tiers", async () => {
    await renderModelOrder({
      models: [
        { model: "order-a", reasoning: reasoning(["low", "high"], "low") },
        { model: "order-b" },
      ],
      routing: { defaultReasoningEffort: "high" },
      config:
        '# Keep this comment\nmodel = "order-a"\nmodel_reasoning_effort = "high"\n' +
        '[model_providers.source]\nmodel_reasoning_effort = "low"\n',
    });
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Make order-b the favorite model" }),
    );
    const effort = screen.getByRole("combobox", {
      name: "Top model default effort",
    });
    expect(effort).toBeDisabled();
    expect(within(effort).getAllByRole("option")).toHaveLength(1);
    await user.click(screen.getByRole("button", { name: "Save order" }));
    await screen.findByText(/Saved the display order for 2 models/);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(
      saved.settingsConfig.codexRouting.defaultReasoningEffort,
    ).toBeUndefined();
    expect(saved.settingsConfig.config).toMatch(/^model = "order-b"/m);
    expect(saved.settingsConfig.config).toBe(
      '# Keep this comment\nmodel = "order-b"\n' +
        '[model_providers.source]\nmodel_reasoning_effort = "low"\n',
    );
  });

  it.each(["ready", "pending", "not_required", null] as const)(
    "reports the %s live projection returned by the order save",
    async (state) => {
      await renderModelOrder();
      vi.mocked(providersApi.updateCodexRouterIfUnchanged).mockResolvedValue(
        state === null
          ? null
          : {
              schemaVersion: 1 as const,
              routerProviderId: "codex-multirouter",
              state,
              warnings: [],
              routes: [],
              lastError: null,
              lastErrorCode: null,
              dependencyFingerprint: "test-fingerprint",
              generatedAt: "2026-10-06T00:00:00Z",
            },
      );
      const user = userEvent.setup();
      await user.click(
        screen.getByRole("button", { name: "Make order-b the favorite model" }),
      );
      await user.click(screen.getByRole("button", { name: "Save order" }));
      const expected =
        state === "pending"
          ? "Order saved. Use Force refresh official model catalog in Status to repair the pending live catalog."
          : state === "not_required" || state === null
            ? "Order saved for this router. It will be projected when this router is activated."
            : /Saved the display order for 3 models/;
      const notice = await screen.findByText(expected);
      const successCalls = vi.mocked(toast.success).mock;
      const saveToastId = successCalls.results[0]?.value;
      expect(saveToastId).toBeDefined();
      expect(toast.error).not.toHaveBeenCalled();
      if (state !== "pending") {
        expect(successCalls.lastCall?.[0]).toBe(notice.textContent);
        expect(toast.warning).not.toHaveBeenCalled();
      } else {
        expect(toast.warning).toHaveBeenCalledOnce();
        expect(toast.warning).toHaveBeenCalledWith(
          notice.textContent,
          expect.objectContaining({ id: saveToastId }),
        );
      }
      expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(
        1,
      );
      expect(
        vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock.calls[0][0]
          .settingsConfig.codexRouting.modelOrder,
      ).toEqual(["order-b", "order-a", "order-c"]);
      expect(
        screen.queryByText(/Failed to save model order/),
      ).not.toBeInTheDocument();
      expect(
        providersApi.inspectCodexMultiRouterProjection,
      ).not.toHaveBeenCalled();
      expect(
        providersApi.retryCodexMultiRouterProjection,
      ).not.toHaveBeenCalled();
    },
  );
});

describe("Model order presentation helpers", () => {
  const models: CodexCatalogModel[] = [
    { model: "z", providerName: "Zulu" },
    { model: "b", providerName: "Alpha" },
    { model: "a", providerName: "Alpha" },
  ];
  it("keeps source provider blocks and sorts only inside each requested block", () => {
    expect(
      sortCodexCatalogModels(models, "provider").map((model) => model.model),
    ).toEqual(["z", "b", "a"]);
    expect(
      sortCodexCatalogModels(models, "provider-model").map(
        (model) => model.model,
      ),
    ).toEqual(["z", "a", "b"]);
    expect(sortCodexCatalogModels(models, "custom")).toEqual(models);
  });
  it("formats the three picker styles without double provider prefixes", () => {
    const model = {
      model: "alias",
      providerName: "OpenRouter",
      displayName: "[ORter] Friendly",
    };
    expect(formatCodexCatalogModelLabel(model, "provider-model")).toBe(
      "[ORter] Friendly",
    );
    expect(formatCodexCatalogModelLabel(model, "model-provider")).toBe(
      "Friendly · ORter",
    );
    expect(formatCodexCatalogModelLabel(model, "model")).toBe("Friendly");
  });
  it("prioritizes coding suitability rather than fabricating popularity or mutating metadata", () => {
    const candidates = [
      { model: "embedding-old", providerName: "Alpha" },
      { model: "coding-6", providerName: "Alpha", contextWindow: 262144 },
      { model: "generic", providerName: "Beta" },
    ];
    const snapshot = JSON.stringify(candidates);
    expect(
      recommendCodexCatalogModels(candidates, 2).map((model) => model.model),
    ).toEqual(["coding-6", "generic"]);
    expect(JSON.stringify(candidates)).toBe(snapshot);
  });

  it("prioritizes observed Codex requests over provider preference, cost and fallback suitability", () => {
    const candidates = [
      { model: "coding-6", providerName: "Preferred" },
      {
        model: "favorite-alias",
        upstreamModel: "gpt-5.6",
        providerName: "Other",
      },
      { model: "provider-popular", providerName: "Preferred" },
    ];
    const stat = (
      model: string,
      providerName: string,
      requestCount: number,
    ): ModelStats => ({
      model,
      providerName,
      requestCount,
      totalTokens: requestCount * 100,
      totalCost: "0",
      avgCostPerRequest: "0",
    });
    expect(
      recommendCodexCatalogModels(candidates, 3, ["Preferred"], {
        codex: [stat("gpt-5.6", "Other", 8)],
        providers: [stat("provider-popular", "Preferred", 1000)],
      }).map((model) => model.model),
    ).toEqual(["favorite-alias", "provider-popular", "coding-6"]);
    expect(recommendCodexCatalogModels(candidates, 0)).toEqual([]);
  });
});

it("没有 MultiRouter 方案时打开工作台不会读取 null settingsConfig", async () => {
  const provider: Provider = {
    id: "valid-provider",
    name: "Valid Provider",
    settingsConfig: {},
  };

  expect(() =>
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider],
        isProxyRunning: false,
        isCodexTakeoverActive: false,
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    ),
  ).not.toThrow();
  expect(
    screen.getByText("Codex multi-model routing workspace"),
  ).toBeInTheDocument();
  expect(
    screen.getByText("Codex egress environment monitoring"),
  ).toBeInTheDocument();
  expect(await screen.findByText("Monitoring healthy")).toBeInTheDocument();
});

describe("Codex MultiRouter workspace route persistence helpers", () => {
  it("puts session consumption before diagnostic request samples in the traffic view", async () => {
    const provider: Provider = {
      id: "traffic-layout",
      name: "Traffic layout",
      settingsConfig: { modelCatalog: { models: [{ model: "model-a" }] } },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    await userEvent.click(
      await screen.findByRole("button", { name: /Traffic/ }),
    );
    const samples = await screen.findByText(
      "Today’s recent request samples (child provider / model)",
    );
    const sync = screen.getByRole("button", { name: /Sync session usage now/ });
    expect(
      sync.compareDocumentPosition(samples) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });
  it("keeps proxy input, cache, and output token dimensions separate", () => {
    const provider: Provider = {
      id: "traffic-provider",
      name: "Traffic Provider",
      settingsConfig: { modelCatalog: { models: [{ model: "model-a" }] } },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );
    const routing = readCodexRouting(plan);
    const routes = routing?.routes ?? [];
    const rows = buildRouteTrafficRows({
      logs: [
        createCodexProxyLog({
          providerId: provider.id,
          model: "model-a",
          requestModel: "model-a",
          inputTokens: 120,
          cacheReadTokens: 80,
          cacheCreationTokens: 20,
          outputTokens: 40,
        }),
      ],
      routes: routes.map((route, index) => ({
        provider: plan,
        route,
        index,
      })),
      selectedPlan: plan,
      providersById: new Map([[provider.id, provider]]),
    });

    expect(rows[0]!).toMatchObject({
      inputTokens: 40,
      cacheReadTokens: 80,
      cacheCreationTokens: 20,
      outputTokens: 40,
    });
  });
  it.each(["deepseek-flash", "deepseek-flash-opencode-go"])(
    "preserves declared reasoning for saved route %s when another provider has the same model",
    async (visibleModel) => {
      const reasoning = {
        schemaVersion: 2 as const,
        supportStatus: "confirmed_supported" as const,
        controlKind: "graded" as const,
        supportedEfforts: ["low", "high", "max"],
        defaultEffort: "max",
        disableAllowed: false,
        upstream: {
          format: "string",
          parameter: "reasoning_effort",
          effortMap: { low: "low", high: "high", max: "max" },
        },
        source: "user",
      };
      const source: Provider = {
        id: "opencode-go",
        name: "OpenCode Go 原生",
        settingsConfig: {
          modelCatalog: { models: [{ model: "deepseek-flash", reasoning }] },
        },
      };
      const duplicate: Provider = {
        ...source,
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {
          modelCatalog: { models: [{ model: "deepseek-flash" }] },
        },
      };
      const plan: Provider = {
        id: "codex-multirouter",
        name: "Codex MultiRouter",
        settingsConfig: {
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            subagentVersion: "v2",
            routes: [
              {
                id: "go-route",
                enabled: true,
                targetProviderId: source.id,
                modelSelection: { mode: "include", models: [visibleModel] },
                ...(visibleModel !== "deepseek-flash"
                  ? { aliases: { [visibleModel]: "deepseek-flash" } }
                  : {}),
              },
            ],
            subagentV2: { schemaVersion: 2, profiles: {} },
          },
        },
      };
      renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [duplicate, source, plan],
          activeProviderId: plan.id,
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          initialProviderId: plan.id,
          initialTab: "subagents",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
      await waitFor(() => {
        expect(
          codexSubagentV2Api.getReasoningCapabilities,
        ).toHaveBeenCalledWith(
          expect.objectContaining({
            modelCatalog: expect.objectContaining({
              models: expect.arrayContaining([
                expect.objectContaining({ model: visibleModel, reasoning }),
              ]),
            }),
          }),
        );
      });
    },
  );
  it("explains safe metadata refresh refusal without implying a network failure", () => {
    expect(
      workspaceErrorMessage("codex_provider_set_probe_required"),
    ).toContain("Probe and explicitly save");
    expect(
      workspaceErrorMessage("codex_provider_set_split_confirmation_required"),
    ).toContain("setup wizard");
    expect(
      workspaceErrorMessage("codex_provider_set_split_confirmation_required"),
    ).toContain("no probe was sent automatically");
  });

  it("turns backend route validation codes into Chinese messages", () => {
    expect(
      workspaceErrorMessage(
        new Error(
          "include_models_empty: include selection requires at least one model",
        ),
      ),
    ).toBe("Select at least one upstream model");
    expect(
      workspaceErrorMessage(
        new Error(
          "legacy_route_requires_migration: Provider p1 is referenced by legacy MultiRouter r1",
        ),
      ),
    ).toBe(
      "This is a legacy route configuration; complete migration before saving",
    );
  });

  it("previews include selection as a strict allowlist", async () => {
    const official: Provider = {
      id: "official-source",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.4" }, { model: "gpt-5.6-sol" }],
        },
      },
    };
    const plan: Provider = {
      id: "strict-router",
      name: "Strict Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "official-route",
              enabled: true,
              targetProviderId: official.id,
              modelSelection: {
                mode: "include",
                models: ["gpt-5.6-sol"],
              },
              match: { models: ["gpt-5.6-sol"], prefixes: ["gpt"] },
              matchPrefixes: ["gpt"],
            },
          ],
        },
      },
    };
    vi.mocked(providersApi.getCodexMultiRouterModelCatalog).mockResolvedValue(
      savedRouterCatalog(plan.id, [
        {
          visibleModel: "gpt-5.6-sol",
          routeId: "official-route",
          targetProviderId: official.id,
        },
      ]),
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [official, plan],
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "test",
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.type(screen.getByPlaceholderText(/gpt-5\.4-mini/), "gpt-5.4");
    await user.click(screen.getByRole("button", { name: "Preview match" }));

    expect(screen.getByText(/gpt-5\.4.*cannot be routed/i)).toBeInTheDocument();
  });

  it("previews routes from the selected plan only", async () => {
    const source: Provider = {
      id: "shared-source",
      name: "Shared Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "shared-model" }] },
      },
    };
    const otherPlan: Provider = {
      id: "other-router",
      name: "Other Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "other-route",
              label: "Other Route",
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "include", models: ["shared-model"] },
              match: { models: ["shared-model"], prefixes: [] },
            },
          ],
        },
      },
    };
    const selectedPlan: Provider = {
      id: "selected-router",
      name: "Selected Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [],
        },
      },
    };
    vi.mocked(providersApi.getCodexMultiRouterModelCatalog).mockImplementation(
      async (providerId) =>
        providerId === selectedPlan.id
          ? savedRouterCatalog(selectedPlan.id)
          : savedRouterCatalog(otherPlan.id, [
              {
                visibleModel: "shared-model",
                routeId: "other-route",
                targetProviderId: source.id,
              },
            ]),
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, otherPlan, selectedPlan],
        activeProviderId: selectedPlan.id,
        initialProviderId: selectedPlan.id,
        initialTab: "test",
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.type(
      screen.getByPlaceholderText(/gpt-5\.4-mini/),
      "shared-model",
    );
    await user.click(screen.getByRole("button", { name: "Preview match" }));

    expect(
      screen.getByText(/shared-model.*cannot be routed/i),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Other Route/)).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "shared-model" }),
    ).not.toBeInTheDocument();
    expect(providersApi.getCodexMultiRouterModelCatalog).toHaveBeenCalledWith(
      selectedPlan.id,
    );
    expect(
      providersApi.getCodexMultiRouterModelCatalog,
    ).not.toHaveBeenCalledWith(otherPlan.id);
  });

  it.each(["exact", "prefix", "alias"] as const)(
    "rejects excluded models in %s previews and suggests only included models",
    async (matchKind) => {
      const source: Provider = {
        id: "curated-preview-source",
        name: "Curated Preview Source",
        settingsConfig: {
          model: "hidden-model",
          modelCatalog: {
            models: [
              { model: "kept-model" },
              { model: "hidden-model", enabled: false },
            ],
          },
        },
      };
      const requestedModel =
        matchKind === "alias" ? "hidden-alias" : "hidden-model";
      const plan: Provider = {
        id: "curated-preview-router",
        name: "Curated Preview Router",
        settingsConfig: {
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            routes: [
              {
                id: "curated-route",
                enabled: true,
                targetProviderId: source.id,
                modelSelection: { mode: "all" },
                match: {
                  models:
                    matchKind === "prefix"
                      ? []
                      : ["kept-model", requestedModel],
                  prefixes: matchKind === "prefix" ? ["hidden-", "kept-"] : [],
                },
                ...(matchKind === "alias"
                  ? { aliases: { "hidden-alias": "hidden-model" } }
                  : {}),
              },
            ],
          },
        },
      };
      vi.mocked(providersApi.getCodexMultiRouterModelCatalog).mockResolvedValue(
        savedRouterCatalog(plan.id, [
          {
            visibleModel: "kept-model",
            routeId: "curated-route",
            targetProviderId: source.id,
          },
        ]),
      );
      renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "test",
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
      expect(
        await screen.findByRole("button", { name: "kept-model" }),
      ).toBeVisible();
      expect(
        screen.queryByRole("button", { name: requestedModel }),
      ).not.toBeInTheDocument();
      const user = userEvent.setup();
      await user.type(
        screen.getByPlaceholderText(/gpt-5\.4-mini/),
        requestedModel,
      );
      await user.click(screen.getByRole("button", { name: "Preview match" }));
      expect(
        screen.getByText(
          `${requestedModel} cannot be routed: it did not match any enabled model rule in the current plan.`,
        ),
      ).toBeVisible();
      expect(providersApi.update).not.toHaveBeenCalled();
    },
  );

  it("does not revive excluded models through saved defaults, exact routes or aliases", () => {
    const source: Provider = {
      id: "curated-projection-source",
      name: "Curated Projection Source",
      settingsConfig: {
        model: "hidden-model",
        config: 'model = "hidden-model"',
        modelCatalog: {
          models: [
            { model: "kept-model" },
            { model: "hidden-model", enabled: false },
          ],
        },
      },
    };
    const plan: Provider = {
      id: "curated-projection-router",
      name: "Curated Projection Router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          spawnAgentModels: ["hidden-model", "hidden-alias", "kept-model"],
          routes: [
            {
              id: "curated-route",
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "all" },
              match: {
                models: ["kept-model", "hidden-model", "hidden-alias"],
                prefixes: ["hidden-"],
              },
              aliases: { "hidden-alias": "hidden-model" },
            },
          ],
        },
        modelCatalog: {
          models: [{ model: "hidden-model" }, { model: "hidden-alias" }],
        },
      },
    };
    const projection = projectCodexModelCatalog(
      plan,
      new Map([[source.id, source]]),
    );
    expect(projection.models.map((model) => model.model)).toEqual([
      "kept-model",
    ]);
    expect(projection.spawnAgentModels).toEqual(["kept-model"]);
    expect(plan.settingsConfig.codexRouting.routes[0].match.models).toContain(
      "hidden-model",
    );

    const allExcluded: Provider = {
      ...source,
      settingsConfig: {
        ...source.settingsConfig,
        modelCatalog: {
          models: source.settingsConfig.modelCatalog.models.map(
            (model: CodexCatalogModel) => ({
              ...model,
              enabled: false,
            }),
          ),
        },
      },
    };
    const emptyProjection = projectCodexModelCatalog(
      plan,
      new Map([[source.id, allExcluded]]),
    );
    expect(emptyProjection.models).toEqual([]);
    expect(emptyProjection.spawnAgentModels).toEqual([]);
  });

  it("shows a readable warning instead of an active default-route control for legacy plans", async () => {
    const relay: Provider = {
      id: "relay-provider",
      name: "DeepSeek Relay",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "deepseek-v4-flash" }] },
      },
    };
    const legacyRouteId = "router-5626e6b9-33cb-4c3b-8d16-af8176e16209";
    const plan: Provider = {
      id: "legacy-router",
      name: "Legacy Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          defaultRouteId: legacyRouteId,
          routes: [
            {
              id: legacyRouteId,
              label: legacyRouteId,
              enabled: true,
              targetProviderId: relay.id,
              modelSelection: { mode: "all" },
              match: { models: ["deepseek-v4-flash"], prefixes: [] },
            },
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [relay, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Edit matching rules" }),
      ).toBeInTheDocument(),
    );
    await user.click(screen.getByRole("button", { name: "Rename" }));

    expect(
      screen.queryByText("Default route", { selector: "label" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(/Legacy default route disabled/),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/The legacy config points to.*DeepSeek Relay/),
    ).toBeInTheDocument();
    expect(screen.queryByText(legacyRouteId)).not.toBeInTheDocument();
  });

  it("uses the target Provider name when a legacy route label is only its UUID", () => {
    expect(
      routeSummaryDisplayName(
        "router-5626e6b9-33cb-4c3b-8d16-af8176e16209",
        "router-5626e6b9-33cb-4c3b-8d16-af8176e16209",
        "DeepSeek Relay",
      ),
    ).toBe("DeepSeek Relay");
    expect(
      routeSummaryDisplayName(
        undefined,
        "router-5626e6b9-33cb-4c3b-8d16-af8176e16209",
        undefined,
      ),
    ).toBe("router-5626e6b9-33cb-4c3b-8d16-af8176e16209");
  });

  it("keeps an opaque legacy route label out of the persisted edit draft", () => {
    const routeId = "router-5626e6b9-33cb-4c3b-8d16-af8176e16209";
    const draft = createRoutePolicyDraft({
      id: routeId,
      route: {
        id: routeId,
        label: routeId,
        targetProviderId: "deepseek-relay",
      },
      provider: {
        id: "deepseek-relay",
        name: "DeepSeek Relay",
      },
      isExisting: true,
      matchModels: [],
      matchPrefixes: [],
    } as any);

    expect(draft.route.id).toBe(routeId);
    expect(draft.route.label).toBe(routeId);
    expect(serializeCodexRouteV2(draft.route, 0).label).toBe(routeId);
    expect(
      routeSummaryDisplayName(draft.route.label, routeId, "DeepSeek Relay"),
    ).toBe("DeepSeek Relay");
  });

  it("serializes only schema v2 route policy and drops inherited secrets and capabilities", () => {
    const route = serializeCodexRouteV2(
      {
        id: "qwen-route",
        label: "Qwen",
        enabled: true,
        targetProviderId: "qwen-provider",
        modelSelection: { mode: "include", models: ["qwen3.8"] },
        match: { models: ["Qwen 3.8"], prefixes: ["qwen"] },
        aliases: { "Qwen 3.8": "qwen3.8" },
        authPolicy: {
          source: "managed_codex_oauth",
          authProvider: "codex_oauth",
          accountId: "account-1",
        } as unknown as CodexRoutingAuthPolicy,
        upstream: {
          baseUrl: "https://must-not-persist.invalid/v1",
          apiFormat: "openai_chat",
          auth: { source: "provider_config" },
          modelMap: { "Qwen 3.8": "qwen3.8" },
        },
        capabilities: {
          textOnly: true,
          supportsReasoning: true,
        },
      },
      0,
    );

    expect(route).toEqual({
      id: "qwen-route",
      label: "Qwen",
      enabled: true,
      targetProviderId: "qwen-provider",
      modelSelection: { mode: "include", models: ["qwen3.8"] },
      matchPrefixes: ["qwen"],
      aliases: { "Qwen 3.8": "qwen3.8" },
      authPolicy: {
        source: "managed_codex_oauth",
        accountId: "account-1",
      },
    });
    expect(route).not.toHaveProperty("upstream");
    expect(route).not.toHaveProperty("capabilities");
  });

  it("does not re-persist authentication policy for the canonical official route", () => {
    const route = serializeCodexRouteV2(
      {
        id: "official-route",
        enabled: true,
        targetProviderId: "codex-official",
        modelSelection: { mode: "all" },
        matchPrefixes: ["gpt"],
        authPolicy: { source: "provider_config" },
      },
      0,
    );

    expect(route).not.toHaveProperty("authPolicy");
    expect(route.matchPrefixes).toEqual(["gpt"]);
  });

  it("normalizes merged v2 routes that are missing modelSelection", () => {
    const plan = {
      id: "merged-router",
      name: "Merged Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "merged-route",
              enabled: true,
              targetProviderId: "target-provider",
              matchPrefixes: ["qwen"],
            },
          ],
        },
      },
    } as Provider;

    expect(readCodexRouting(plan)?.routes?.[0]).toMatchObject({
      modelSelection: { mode: "all" },
      match: { models: [], prefixes: ["qwen"] },
    });
  });

  it("edits and saves only schema v2 route policy with canonical include models", async () => {
    const qwen: Provider = {
      id: "codex-qwen-policy",
      name: "Qwen Policy",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "qwen-visible", upstreamModel: "qwen3.8" },
            { model: "qwen3.8-coder" },
          ],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([qwen], [qwen]),
      qwen,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [qwen, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.selectOptions(
      screen.getByLabelText("Model selection scope: Qwen Policy"),
      "include",
    );
    expect(
      screen.getByLabelText("Select upstream models qwen-visible"),
    ).toBeInTheDocument();
    expect(
      screen.queryByLabelText("Select upstream models qwen3.8"),
    ).not.toBeInTheDocument();
    await user.click(
      screen.getByLabelText("Select upstream models qwen3.8-coder"),
    );
    fireEvent.change(screen.getByLabelText("Match prefixes: Qwen Policy"), {
      target: { value: "qwen, qw" },
    });
    fireEvent.change(
      screen.getByLabelText("Visible alias mapping: Qwen Policy"),
      { target: { value: "Qwen Latest=qwen-visible" } },
    );
    await user.selectOptions(
      screen.getByLabelText("authentication policy: Qwen Policy"),
      "managed_codex_oauth",
    );
    fireEvent.change(
      screen.getByLabelText("Managed OAuth account ID: Qwen Policy"),
      { target: { value: "oauth-account-1" } },
    );

    expect(screen.queryByLabelText(/Base URL/i)).not.toBeInTheDocument();
    expect(screen.queryByLabelText(/API Key/i)).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText(/Upstream protocol/i),
    ).not.toBeInTheDocument();
    expect(screen.queryByLabelText(/Capabilities/i)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => expect(providersApi.update).toHaveBeenCalled());
    const savedPlan = vi.mocked(providersApi.update).mock.calls.at(-1)?.[0];
    const savedRoute = (
      savedPlan?.settingsConfig.codexRouting as { routes?: unknown[] }
    )?.routes?.[0] as Record<string, unknown> | undefined;
    expect(savedRoute).toMatchObject({
      label: "Qwen Policy",
      targetProviderId: qwen.id,
      modelSelection: { mode: "include", models: ["qwen-visible"] },
      matchPrefixes: ["qwen", "qw"],
      aliases: { "Qwen Latest": "qwen-visible" },
      authPolicy: {
        source: "managed_codex_oauth",
        accountId: "oauth-account-1",
      },
    });
    expect(savedRoute).not.toHaveProperty("upstream");
    expect(savedRoute).not.toHaveProperty("capabilities");
  });

  it("saves collision-renamed credential aliases against their original provider rows", async () => {
    const credentialRows = [
      {
        model: "wire--ccg-a",
        upstreamModel: "wire",
        apiKeyGroupId: "a",
        apiKeyGroupGenerated: true,
      },
      {
        model: "wire--codex-key-south-relay-b",
        upstreamModel: "wire",
        apiKeyGroupId: "b",
        apiKeyGroupGenerated: true,
      },
    ];
    const north: Provider = {
      id: "north-relay",
      name: "North Relay",
      category: "custom",
      settingsConfig: { modelCatalog: { models: credentialRows } },
    };
    const south: Provider = {
      id: "south-relay",
      name: "South Relay",
      category: "custom",
      settingsConfig: { modelCatalog: { models: credentialRows } },
    };
    const sources = [north, south];
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan(sources, sources),
      north,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [north, south, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(
      screen.getByRole("button", { name: "Select all and enable" }),
    );
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const savedPlan = vi.mocked(providersApi.update).mock.calls[0][0];
    const southRoute = readCodexRouting(savedPlan)?.routes?.find(
      (route) => route.targetProviderId === south.id,
    );
    expect(southRoute).toMatchObject({
      modelSelection: { mode: "all" },
      aliases: {
        "wire--ccg-a-south-relay": "wire--ccg-a",
        "wire--codex-key-south-relay-b-south-relay":
          "wire--codex-key-south-relay-b",
      },
    });
    expect(
      buildModelCatalogForRoutes(
        savedPlan,
        [southRoute!],
        new Map([[south.id, south]]),
      ).models.map(({ model, apiKeyGroupId }) => ({ model, apiKeyGroupId })),
    ).toEqual([
      { model: "wire--ccg-a-south-relay", apiKeyGroupId: "a" },
      {
        model: "wire--codex-key-south-relay-b-south-relay",
        apiKeyGroupId: "b",
      },
    ]);
  });

  it("keeps official route matching editable while authentication is inherited", async () => {
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.6-sol" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([official], [official]),
      official,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [official, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );

    expect(
      screen.getByLabelText("Match prefixes: OpenAI Official"),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText("Visible alias mapping: OpenAI Official"),
    ).toBeInTheDocument();
    expect(
      screen.queryByLabelText(
        "Authentication policy reference: OpenAI Official",
      ),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(/Authentication is inherited from OpenAI Official/),
    ).toBeInTheDocument();
  });

  it("lets a fixed route switch back to automatic Provider following immediately", async () => {
    const deepseek: Provider = {
      id: "codex-deepseek-vision",
      name: "DeepSeek Responses",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "deepseek-v4-flash" },
            { model: "deepseek-v4-flash-vision-exp" },
            { model: "deepseek-v4-pro" },
          ],
        },
      },
    };
    const plan: Provider = {
      id: "codex-multirouter",
      name: "New Codex MultiRouter",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "router-deepseek",
              label: "DeepSeek Responses",
              enabled: true,
              targetProviderId: deepseek.id,
              modelSelection: {
                mode: "include",
                models: ["deepseek-v4-flash", "deepseek-v4-pro"],
              },
              authPolicy: { source: "provider_config" },
            },
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [deepseek, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    expect(
      screen.getByText(
        "Connected 2/3 models; Not connected: deepseek-v4-flash-vision-exp",
      ),
    ).toBeInTheDocument();

    await userEvent
      .setup()
      .click(
        screen.getByRole("button", { name: "Follow all models automatically" }),
      );

    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const savedPlan = vi.mocked(providersApi.update).mock.calls[0]?.[0];
    expect(
      savedPlan.settingsConfig?.codexRouting?.routes?.[0]?.modelSelection,
    ).toEqual({ mode: "all" });
  });

  it("does not block saving an inactive route whose fixed model selection is empty", async () => {
    const source: Provider = {
      id: "default",
      name: "default",
      category: "custom",
      settingsConfig: { modelCatalog: { models: [] } },
    };
    const plan: Provider = {
      id: "codex-multirouter",
      name: "New Codex MultiRouter",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "router-default",
              label: "default",
              enabled: false,
              targetProviderId: source.id,
              modelSelection: { mode: "include", models: [] },
              authPolicy: { source: "provider_config" },
            },
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => expect(providersApi.update).toHaveBeenCalled());
    expect(
      screen.queryByText("Select at least one upstream model"),
    ).not.toBeInTheDocument();
  });

  it("blocks saving when an alias target is not a canonical provider model", async () => {
    const qwen: Provider = {
      id: "codex-qwen-invalid-alias",
      name: "Qwen Invalid Alias",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.8" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([qwen], [qwen]),
      qwen,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [qwen, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.type(
      screen.getByLabelText("Visible alias mapping: Qwen Invalid Alias"),
      "Broken=missing-model",
    );
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    expect(
      screen.getByText(
        "Alias target “missing-model” is not in the target provider upstream model list",
      ),
    ).toBeInTheDocument();
    expect(providersApi.update).not.toHaveBeenCalled();
  });

  it("shows a redacted migration preview and shares one fresh provider read", async () => {
    const source: Provider = {
      id: "qwen",
      name: "Qwen",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://private.invalid/v1",
        auth: { OPENAI_API_KEY: "must-not-render" },
        modelCatalog: { models: [{ model: "qwen3.8" }] },
      },
    };
    const legacyPlan: Provider = {
      id: "legacy-router",
      name: "Legacy Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          routes: [
            {
              id: "qwen-route",
              targetProviderId: "qwen",
              match: { models: ["qwen3.8"] },
              upstream: {
                apiFormat: "openai_chat",
                apiKey: "legacy-secret",
                auth: { source: "provider_config" },
              },
            },
          ],
        },
      },
    };
    vi.mocked(providersApi.getCodexMultiRouterRevision).mockResolvedValue(
      "revision-1",
    );
    vi.mocked(providersApi.previewCodexMultiRouterMigration).mockResolvedValue({
      schemaVersion: 2,
      providerId: legacyPlan.id,
      expectedRevision: "revision-1",
      planToken: "opaque-plan-token",
      diff: {
        removedRouteFields: ["upstream.apiFormat", "upstream.apiKey"],
        createdProviderIds: ["qwen-migrated"],
        changedRouteIds: ["qwen-route"],
      },
      warnings: ["需要创建迁移 Provider"],
      generatedProviders: [
        {
          id: "qwen-migrated",
          name: "Qwen migrated",
          migrationGenerated: true,
          sourceProviderId: "qwen",
        },
      ],
    });

    const oldInventory = { [source.id]: source, [legacyPlan.id]: legacyPlan };
    const newInventory = {
      ...oldInventory,
      [legacyPlan.id]: {
        ...createDraftRoutingPlan([source], [source]),
        id: legacyPlan.id,
        name: legacyPlan.name,
      },
    };
    const pendingOldRead = createDeferred<Record<string, Provider>>();
    vi.mocked(providersApi.getAll)
      .mockReturnValueOnce(pendingOldRead.promise)
      .mockResolvedValue(newInventory);
    vi.mocked(providersApi.applyCodexMultiRouterMigration).mockResolvedValue({
      providerId: legacyPlan.id,
      revision: "revision-2",
      createdProviderIds: [],
      alreadyApplied: false,
    });

    function ObservedWorkspace() {
      const { data } = useProvidersQuery("codex");
      return React.createElement(CodexRouterWorkspacePage, {
        providers: Object.values(data?.providers ?? oldInventory),
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: legacyPlan.id,
        initialProviderId: legacyPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      });
    }
    const { queryClient } = renderWorkspace(
      React.createElement(ObservedWorkspace),
    );
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );

    expect(
      await screen.findByRole("heading", {
        name: "Migrate legacy MultiRouter to schema v2",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("需要创建迁移 Provider")).toBeInTheDocument();
    expect(screen.getByText(/Qwen migrated/)).toBeInTheDocument();
    expect(screen.queryByText("legacy-secret")).not.toBeInTheDocument();
    expect(screen.queryByText("must-not-render")).not.toBeInTheDocument();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(providersApi.getAll).toHaveBeenCalledTimes(1);

    await user.click(
      screen.getByRole("button", { name: "Apply migration and continue" }),
    );
    expect(
      await screen.findByText(
        "The legacy plan was migrated to schema v2; review it before saving rules.",
      ),
    ).toBeInTheDocument();
    await act(async () => pendingOldRead.resolve(oldInventory));
    expect(providersApi.getAll).toHaveBeenCalledTimes(2);
    expect(queryClient.getQueryData(["providers", "codex"])).toEqual({
      providers: newInventory,
    });
  });

  it("normalizes missing and invalid subagent versions to V2 while preserving V1", () => {
    const planWith = (subagentVersion?: unknown): Provider => ({
      id: `router-${String(subagentVersion)}`,
      name: "Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          routes: [],
          ...(subagentVersion === undefined ? {} : { subagentVersion }),
        },
      },
    });

    expect((readCodexRouting(planWith()) as any)?.subagentVersion).toBe("v2");
    expect(
      (readCodexRouting(planWith("unexpected")) as any)?.subagentVersion,
    ).toBe("v2");
    expect((readCodexRouting(planWith("v1")) as any)?.subagentVersion).toBe(
      "v1",
    );
  });

  it("does not infer a legacy route target from an ambiguous shared model", () => {
    const providerA = {
      id: "relay-a",
      name: "Relay A",
      settingsConfig: {
        modelCatalog: { models: [{ model: "shared-model" }] },
      },
    } as Provider;
    const providerB = {
      id: "relay-b",
      name: "Relay B",
      settingsConfig: {
        modelCatalog: { models: [{ model: "shared-model" }] },
      },
    } as Provider;
    const routes = [
      {
        id: "legacy-route",
        label: "legacy-route",
        match: { models: ["shared-model"] },
      },
      {
        id: "relay-a-route",
        targetProviderId: "relay-a",
        match: { models: ["shared-model"] },
      },
    ];

    expect(
      dedupeCodexRoutesBySemanticProvider(routes, [providerA, providerB]),
    ).toEqual(routes);
  });

  it("按 Router 官方认证与账号池 Desktop 成员展示生成门面", () => {
    expect(
      resolveCodexRouterAuthFacadeLabel({ mode: "desktop_current_login" }),
    ).toBe("Desktop / hybrid authentication");
    expect(resolveCodexRouterAuthFacadeLabel({ mode: "managed_oauth" })).toBe(
      "CCSM-managed authentication",
    );
    expect(
      resolveCodexRouterAuthFacadeLabel(
        { mode: "account_pool" },
        {
          enabled: true,
          entries: [
            {
              accountId: "native_codex_auth",
              enabled: true,
              reservePercent: 5,
            },
          ],
        },
      ),
    ).toBe("Desktop / hybrid authentication");
    expect(
      resolveCodexRouterAuthFacadeLabel(
        { mode: "account_pool" },
        {
          enabled: true,
          entries: [
            {
              accountId: "native_codex_auth",
              enabled: false,
              reservePercent: 5,
            },
          ],
        },
      ),
    ).toBe("CCSM-managed authentication");
    expect(resolveCodexRouterAuthFacadeLabel({ mode: "account_pool" })).toBe(
      "Pending confirmation",
    );
  });

  it("refreshes an official OAuth Provider without rewriting its MultiRouter route", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      { id: "gpt-5.5", ownedBy: "openai", contextWindow: 272000 },
      { id: "gpt-5.6-sol", ownedBy: "openai", contextWindow: 272000 },
    ]);
    const provider: Provider = {
      id: "openai-official",
      name: "OpenAI Official",
      category: "official",
      meta: {
        providerType: "codex_oauth",
        authBinding: {
          source: "managed_codex_oauth",
          accountId: "account-56",
        },
      },
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-5.5",
              upstreamModel: "gpt-5.5",
              contextWindow: 272000,
            },
          ],
        },
      },
    };
    const planDraft = createDraftRoutingPlan([provider], [provider]);
    const route = normalizeCodexRouteForSave(
      {
        label: provider.name,
        targetProviderId: provider.id,
        match: { models: ["gpt-5.5"] },
      },
      0,
      new Set<string>(),
    );
    const plan: Provider = {
      ...planDraft,
      settingsConfig: {
        ...planDraft.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: route.id,
          routes: [route],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(fetchCodexOauthModels).toHaveBeenCalledWith("account-56"),
    );
    await waitFor(() => {
      const savedProvider = vi
        .mocked(providersApi.update)
        .mock.calls.map(([updated]) => updated)
        .find((updated) => updated.id === provider.id);
      expect(
        savedProvider?.settingsConfig?.modelCatalog?.models.map(
          (model: { model: string }) => model.model,
        ),
      ).toEqual(["gpt-5.5", "gpt-5.6-sol"]);

      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(([updated]) => updated.id === plan.id),
      ).toBe(false);
    });
    expect(fetchModelsForConfig).not.toHaveBeenCalled();
  });

  it("refreshes only providers referenced by enabled routes", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      { id: "gpt-5.6-sol", ownedBy: "openai", contextWindow: 272000 },
    ]);
    const enabledProvider: Provider = {
      id: "openai-enabled",
      name: "OpenAI Enabled",
      category: "official",
      meta: {
        providerType: "codex_oauth",
        authBinding: {
          source: "managed_codex_oauth",
          accountId: "account-enabled",
        },
      },
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    };
    const disabledProvider: Provider = {
      id: "openai-disabled",
      name: "OpenAI Disabled",
      category: "official",
      meta: {
        providerType: "codex_oauth",
        authBinding: {
          source: "managed_codex_oauth",
          accountId: "account-disabled",
        },
      },
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.4" }] },
      },
    };
    const planDraft = createDraftRoutingPlan(
      [enabledProvider, disabledProvider],
      [enabledProvider, disabledProvider],
    );
    const plan: Provider = {
      ...planDraft,
      settingsConfig: {
        ...planDraft.settingsConfig,
        codexRouting: {
          enabled: true,
          routes: [
            {
              id: "enabled-route",
              enabled: true,
              targetProviderId: enabledProvider.id,
              match: { models: ["gpt-5.5"], prefixes: [] },
              upstream: {},
            },
            {
              id: "disabled-route",
              enabled: false,
              targetProviderId: disabledProvider.id,
              match: { models: ["gpt-5.4"], prefixes: [] },
              upstream: {},
            },
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [enabledProvider, disabledProvider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(fetchCodexOauthModels).toHaveBeenCalledWith("account-enabled"),
    );
    expect(fetchCodexOauthModels).not.toHaveBeenCalledWith("account-disabled");
  });

  it("clears disabled provider refresh state and refreshes again after re-enabling", async () => {
    vi.mocked(fetchModelsForConfig).mockImplementation(
      () => new Promise(() => {}),
    );
    const provider: Provider = {
      id: "toggle-refresh-provider",
      name: "Toggle Refresh Provider",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://toggle-refresh.example/v1",
        auth: { OPENAI_API_KEY: "toggle-key" },
        modelCatalog: { models: [{ model: "toggle-model" }] },
      },
    };
    const basePlan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    /// 在同一工作台实例中切换 route，覆盖停用Status清理和重新启用刷新。
    function RefreshToggleHarness() {
      const [enabled, setEnabled] = React.useState(true);
      const routes = readCodexRouting(basePlan)?.routes ?? [];
      const plan: Provider = {
        ...basePlan,
        settingsConfig: {
          ...basePlan.settingsConfig,
          codexRouting: {
            ...readCodexRouting(basePlan),
            enabled: true,
            routes: routes.map((route) => ({ ...route, enabled })),
          },
        },
      };
      return React.createElement(
        React.Fragment,
        null,
        React.createElement(
          "button",
          { type: "button", onClick: () => setEnabled((value) => !value) },
          "切换测试路由",
        ),
        React.createElement(CodexRouterWorkspacePage, {
          providers: [provider, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "routes",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
    }

    renderWorkspace(React.createElement(RefreshToggleHarness));
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));
    expect(screen.getByText("Reading model list...")).toBeInTheDocument();

    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "切换测试路由" }));
    await waitFor(() =>
      expect(
        screen.queryByText("Reading model list..."),
      ).not.toBeInTheDocument(),
    );

    await user.click(screen.getByRole("button", { name: "切换测试路由" }));
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));
  });

  it("invalidates an in-flight refresh before saving a disabled route", async () => {
    const modelRefresh = createDeferred<FetchedModel[]>();
    const routeSave = createDeferred<boolean>();
    vi.mocked(fetchModelsForConfig).mockReturnValue(modelRefresh.promise);
    const provider: Provider = {
      id: "save-race-provider",
      name: "Save Race Provider",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://save-race.example/v1",
        auth: { OPENAI_API_KEY: "save-race-key" },
        modelCatalog: { models: [{ model: "old-model" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );
    vi.mocked(providersApi.update).mockImplementation((updated) =>
      updated.id === plan.id ? routeSave.promise : Promise.resolve(true),
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(screen.getByRole("button", { name: "Already Enabled" }));
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => {
      const savedPlan = vi
        .mocked(providersApi.update)
        .mock.calls.map(([updated]) => updated)
        .find((updated) => updated.id === plan.id);
      expect(savedPlan).toBeDefined();
      if (!savedPlan) throw new Error("未捕获到停用 route 的保存请求");
      expect(readCodexRouting(savedPlan)?.routes?.[0]?.enabled).toBe(false);
      expect(savedPlan.settingsConfig).not.toHaveProperty("modelCatalog");
    });

    await act(async () => {
      modelRefresh.resolve([
        { id: "late-model", ownedBy: "save-race", contextWindow: 128000 },
      ]);
      await Promise.resolve();
    });
    expect(
      vi
        .mocked(providersApi.update)
        .mock.calls.some(([updated]) => updated.id === provider.id),
    ).toBe(false);

    await act(async () => {
      routeSave.resolve(true);
      await Promise.resolve();
    });
  });

  it("keeps a legacy inline OAuth route read-only during Provider catalog refresh", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      { id: "gpt-5.5", ownedBy: "openai", contextWindow: 272000 },
      { id: "gpt-5.6-luna", ownedBy: "openai", contextWindow: 272000 },
      { id: "gpt-5.6-sol", ownedBy: "openai", contextWindow: 272000 },
      { id: "gpt-5.6-terra", ownedBy: "openai", contextWindow: 272000 },
    ]);
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    };
    const planDraft = createDraftRoutingPlan([], []);
    const legacyRoute = normalizeCodexRouteForSave(
      {
        label: official.name,
        match: { models: ["gpt-5.5"], prefixes: ["gpt-"] },
      },
      0,
      new Set<string>(),
    );
    delete legacyRoute.targetProviderId;
    legacyRoute.upstream!.auth = { source: "managed_codex_oauth" };
    const legacyPlan: Provider = {
      ...planDraft,
      id: "codex-openai-router",
      name: "OpenAI Multi-Model Router",
      settingsConfig: {
        ...planDraft.settingsConfig,
        modelCatalog: {
          models: [{ model: "gpt-5.5" }],
          spawnAgentModels: ["gpt-5.5"],
        },
        codexRouting: {
          enabled: true,
          defaultRouteId: legacyRoute.id,
          routes: [legacyRoute],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [official, legacyPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: legacyPlan.id,
        initialProviderId: legacyPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(([updated]) => updated.id === official.id),
      ).toBe(true),
    );
    expect(
      vi
        .mocked(providersApi.update)
        .mock.calls.some(([updated]) => updated.id === legacyPlan.id),
    ).toBe(false);
  });

  it.each([
    { scenario: "a current catalog", normalize: false },
    {
      scenario: "legacy settings and a stale protocol override",
      normalize: true,
    },
  ])(
    "refreshes matching Routes model rows with $scenario",
    async ({ normalize }) => {
      const refresh = createDeferred<FetchedModel[]>();
      const models = [{ id: "saved-model", ownedBy: null }];
      vi.mocked(fetchModelsForConfig).mockReturnValueOnce(refresh.promise);
      const canonical = providerWithFetchedModelCatalog(
        {
          id: "unchanged-refresh-source",
          name: "Saved Source",
          category: "custom",
          settingsConfig: {
            baseUrl: "https://source.example.invalid/v1",
            auth: { OPENAI_API_KEY: "redacted-test-credential" },
            modelCatalog: { models: [] },
          },
        },
        models,
      );
      const source: Provider = normalize
        ? {
            ...canonical,
            settingsConfig: {
              ...canonical.settingsConfig,
              model_catalog: { models: [{ model: "legacy-model" }] },
            },
            meta: {
              codexProtocolOverrides: { "removed-model": "openai_chat" },
            },
          }
        : canonical;
      const plan = withEnabledProviderRoute(
        createDraftRoutingPlan([source], [source]),
        source,
      );
      const { queryClient } = renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "routes",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
      const invalidate = vi.spyOn(queryClient, "invalidateQueries");
      const setQueryData = vi.spyOn(queryClient, "setQueryData");
      await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());

      await act(async () => {
        refresh.resolve(models);
      });

      if (normalize) {
        expect(
          screen.getByText("Read and updated 1 models."),
        ).toBeInTheDocument();
        expect(providersApi.update).toHaveBeenCalledOnce();
        expect(providersApi.update).toHaveBeenCalledWith(
          { ...canonical, meta: { codexProtocolOverrides: {} } },
          "codex",
          undefined,
          source,
        );
        expectInvalidatedQueryRoots(queryClient, invalidate, [
          ["providers", "codex"],
          ["codex-provider-adaptation-summaries"],
          ["orchestration", "projection"],
        ]);
        return;
      }

      expect(
        screen.getByText("The saved model catalog is already current."),
      ).toBeInTheDocument();
      expect(providersApi.update).not.toHaveBeenCalled();
      expect(invalidate).not.toHaveBeenCalledWith({
        queryKey: ["providers", "codex"],
      });
      expect(setQueryData).not.toHaveBeenCalledWith(
        ["providers", "codex"],
        expect.anything(),
      );
    },
  );

  it("reports each overlapping refresh and reconciles the provider inventory once", async () => {
    const firstRefresh = createDeferred<FetchedModel[]>();
    const secondRefresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig)
      .mockReturnValueOnce(firstRefresh.promise)
      .mockReturnValueOnce(secondRefresh.promise);
    const providerA: Provider = {
      id: "codex-source-a",
      name: "Provider A",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://a.example/v1",
        auth: { OPENAI_API_KEY: "key-a" },
        modelCatalog: { models: [{ model: "old-a" }] },
      },
    };
    const providerB: Provider = {
      id: "codex-source-b",
      name: "Provider B",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://b.example/v1",
        auth: { OPENAI_API_KEY: "key-b" },
        modelCatalog: { models: [{ model: "old-b" }] },
      },
    };
    const plan = createDraftRoutingPlan(
      [providerA, providerB],
      [providerA, providerB],
    );
    const usedRouteIds = new Set<string>();
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: providerA.name,
          targetProviderId: providerA.id,
          match: { models: ["model-a"] },
        },
        0,
        usedRouteIds,
      ),
      normalizeCodexRouteForSave(
        {
          label: providerB.name,
          targetProviderId: providerB.id,
          match: { models: ["model-b"] },
        },
        1,
        usedRouteIds,
      ),
    ];
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };

    const { queryClient } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [providerA, providerB, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));

    firstRefresh.resolve([{ id: "model-a", ownedBy: null }]);
    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(([provider]) => provider.id === providerA.id),
      ).toBe(true),
    );

    expect(
      await screen.findByText("Read and updated 0 models."),
    ).toBeInTheDocument();
    expect(invalidate).not.toHaveBeenCalled();

    secondRefresh.resolve([{ id: "model-b", ownedBy: null }]);
    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(([provider]) => provider.id === providerB.id),
      ).toBe(true),
    );
    await waitFor(() =>
      expect(screen.getAllByText("Read and updated 0 models.")).toHaveLength(2),
    );
    expectInvalidatedQueryRoots(queryClient, invalidate, [
      ["providers", "codex"],
      ["codex-provider-adaptation-summaries"],
      ["orchestration", "projection"],
    ]);
  });

  it("reports a later refresh error and reconciles the earlier save once", async () => {
    const firstRefresh = createDeferred<FetchedModel[]>();
    const secondRefresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig)
      .mockReturnValueOnce(firstRefresh.promise)
      .mockReturnValueOnce(secondRefresh.promise);
    const providerA: Provider = {
      id: "codex-error-source-a",
      name: "Provider A",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://a.example/v1",
        auth: { OPENAI_API_KEY: "key-a" },
        modelCatalog: { models: [{ model: "old-a" }] },
      },
    };
    const providerB: Provider = {
      id: "codex-error-source-b",
      name: "Provider B",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://b.example/v1",
        auth: { OPENAI_API_KEY: "key-b" },
        modelCatalog: { models: [{ model: "old-b" }] },
      },
    };
    const plan = createDraftRoutingPlan(
      [providerA, providerB],
      [providerA, providerB],
    );
    const usedRouteIds = new Set<string>();
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: providerA.name,
          targetProviderId: providerA.id,
          match: { models: ["model-a"] },
        },
        0,
        usedRouteIds,
      ),
      normalizeCodexRouteForSave(
        {
          label: providerB.name,
          targetProviderId: providerB.id,
          match: { models: ["model-b"] },
        },
        1,
        usedRouteIds,
      ),
    ];
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };

    const { queryClient } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [providerA, providerB, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));

    firstRefresh.resolve([{ id: "model-a", ownedBy: null }]);
    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(([provider]) => provider.id === providerA.id),
      ).toBe(true),
    );

    secondRefresh.reject(new Error("network timeout"));
    await waitFor(() =>
      expect(
        screen.getByText(
          "Model catalog read or write did not complete: Operation failed. Check the current configuration or see the logs for details.",
        ),
      ).toBeInTheDocument(),
    );
    expectInvalidatedQueryRoots(queryClient, invalidate, [
      ["providers", "codex"],
      ["codex-provider-adaptation-summaries"],
      ["orchestration", "projection"],
    ]);
  });

  it("reconciles an in-flight refresh against the latest same-key provider without reverting saved edits", async () => {
    const refresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig).mockReturnValueOnce(refresh.promise);
    const source: Provider = {
      id: "same-key-refresh-source",
      name: "Original Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://same-key.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: {
          models: [{ model: "visible-alias", upstreamModel: "wire-model" }],
        },
        sourceSetting: "original",
      },
      notes: "original",
      meta: { customUserAgent: "unchanged-agent", costMultiplier: "1" },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const props = {
      providers: [source, plan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };
    const { rerenderWorkspace } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());

    const editedSource: Provider = {
      ...source,
      name: "Saved Source Name",
      settingsConfig: {
        ...source.settingsConfig,
        sourceSetting: "saved",
        modelCatalog: {
          models: [
            {
              model: "visible-alias",
              upstreamModel: "wire-model",
              displayName: "Saved model label",
              enabled: false,
            },
          ],
        },
      },
      notes: "saved",
      meta: { ...source.meta, costMultiplier: "2" },
    };
    rerenderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        ...props,
        providers: [editedSource, plan],
      }),
    );
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();

    refresh.resolve([
      { id: "wire-model", ownedBy: null, contextWindow: 131072 },
    ]);
    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const savedSource = vi.mocked(providersApi.update).mock.calls[0][0];
    expect(savedSource).toMatchObject({
      id: source.id,
      name: "Saved Source Name",
      settingsConfig: {
        sourceSetting: "saved",
        modelCatalog: {
          models: [
            {
              model: "visible-alias",
              upstreamModel: "wire-model",
              displayName: "Saved model label",
              enabled: false,
              contextWindow: 131072,
            },
          ],
        },
      },
      notes: "saved",
      meta: { costMultiplier: "2" },
    });
    expect(providersApi.update).toHaveBeenCalledWith(
      savedSource,
      "codex",
      undefined,
      editedSource,
    );
    await waitFor(() =>
      expect(
        screen.getByText("Read and updated 0 models."),
      ).toBeInTheDocument(),
    );
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
  });

  it("releases a refreshed catalog overlay when a newer same-key provider is received", async () => {
    const refresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig).mockReturnValueOnce(refresh.promise);
    const source: Provider = {
      id: "overlay-refresh-source",
      name: "Overlay Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://overlay.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const props = {
      providers: [source, plan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };
    const { rerenderWorkspace } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());
    refresh.resolve([{ id: "fetched-model", ownedBy: null }]);
    await waitFor(() =>
      expect(
        screen.getByText("Read and updated 1 models."),
      ).toBeInTheDocument(),
    );
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));
    expect(screen.getByText("fetched-model")).toBeInTheDocument();

    const editedSource: Provider = {
      ...source,
      settingsConfig: {
        ...source.settingsConfig,
        modelCatalog: {
          models: [
            { model: "fetched-model", enabled: false },
            { model: "saved-after-refresh", enabled: true },
          ],
        },
      },
    };
    rerenderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        ...props,
        providers: [editedSource, plan],
      }),
    );

    await waitFor(() =>
      expect(screen.getByText("saved-after-refresh")).toBeInTheDocument(),
    );
    expect(screen.queryByText("fetched-model")).not.toBeInTheDocument();
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
    expect(providersApi.update).toHaveBeenCalledOnce();
  });

  it("does not publish a refresh after a newer provider arrives while its guarded save is pending", async () => {
    const save = createDeferred<boolean>();
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "fetched-model", ownedBy: null },
    ]);
    vi.mocked(providersApi.update).mockReturnValueOnce(save.promise);
    const source: Provider = {
      id: "pending-save-source",
      name: "Pending Save Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://pending-save.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const props = {
      providers: [source, plan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };
    const { rerenderWorkspace } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );
    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const editedSource: Provider = {
      ...source,
      settingsConfig: {
        ...source.settingsConfig,
        modelCatalog: { models: [{ model: "saved-after-refresh" }] },
      },
    };
    rerenderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        ...props,
        providers: [editedSource, plan],
      }),
    );
    await act(async () => save.resolve(true));
    await waitFor(() =>
      expect(
        screen.queryByText(
          "Read 1 models; writing them to local configuration...",
        ),
      ).not.toBeInTheDocument(),
    );
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));
    expect(screen.getByText("saved-after-refresh")).toBeInTheDocument();
    expect(screen.queryByText("fetched-model")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Read and updated 1 models."),
    ).not.toBeInTheDocument();
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
    expect(providersApi.update).toHaveBeenCalledOnce();
  });

  it("reports a guarded refresh conflict without publishing or retrying its stale catalog", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "conflicting-model", ownedBy: null },
    ]);
    vi.mocked(providersApi.update).mockRejectedValueOnce(
      new Error("provider_update_conflict"),
    );
    const source: Provider = {
      id: "conflicting-refresh-source",
      name: "Conflicting Refresh Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://conflict.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    await waitFor(() =>
      expect(
        screen.getByText(
          "The configuration changed while syncing models. Your newer settings were kept; sync again to refresh the model list.",
        ),
      ).toBeInTheDocument(),
    );
    expect(
      screen.queryByText(/provider_update_conflict/),
    ).not.toBeInTheDocument();
    expect(providersApi.update).toHaveBeenCalledWith(
      expect.any(Object),
      "codex",
      undefined,
      source,
    );
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));
    expect(screen.queryByText("conflicting-model")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Read and updated 1 models."),
    ).not.toBeInTheDocument();
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
    expect(providersApi.update).toHaveBeenCalledOnce();
  });

  it("explains that safe model sync requires an updated and restarted native backend", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "unsaved-model", ownedBy: null },
    ]);
    vi.mocked(providersApi.update).mockRejectedValueOnce(
      new Error("provider_refresh_backend_update_required"),
    );
    const source: Provider = {
      id: "old-backend-refresh-source",
      name: "Old Backend Refresh Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://old-backend.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    await waitFor(() =>
      expect(
        screen.getByText(
          "Safe model sync requires the updated CCSwitch backend. Rebuild or update CCSwitch, then fully quit and restart it before syncing again. Your provider settings were not changed.",
        ),
      ).toBeInTheDocument(),
    );
    expect(
      screen.queryByText(/provider_refresh_backend_update_required/),
    ).not.toBeInTheDocument();
    expect(providersApi.update).toHaveBeenCalledWith(
      expect.any(Object),
      "codex",
      undefined,
      source,
    );
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));
    expect(screen.queryByText("unsaved-model")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Read and updated 1 models."),
    ).not.toBeInTheDocument();
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
    expect(providersApi.update).toHaveBeenCalledOnce();
  });

  it("does not recreate a removed provider when its model refresh finishes", async () => {
    const refresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig).mockReturnValueOnce(refresh.promise);
    const source: Provider = {
      id: "removed-refresh-source",
      name: "Removed Refresh Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://removed.example.invalid/v1",
        auth: { OPENAI_API_KEY: "redacted-test-credential" },
        modelCatalog: { models: [{ model: "old-model" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const props = {
      providers: [source, plan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };
    const { rerenderWorkspace } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());
    rerenderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        ...props,
        providers: [plan],
      }),
    );
    await act(async () =>
      refresh.resolve([{ id: "late-model", ownedBy: null }]),
    );
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(screen.queryByText("late-model")).not.toBeInTheDocument();
    expect(screen.queryByText("Reading model list...")).not.toBeInTheDocument();
  });

  it("restarts provider refresh when the api key changes and ignores the stale request", async () => {
    const staleRefresh = createDeferred<FetchedModel[]>();
    const currentRefresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig)
      .mockReturnValueOnce(staleRefresh.promise)
      .mockReturnValueOnce(currentRefresh.promise);
    const provider: Provider = {
      id: "codex-keyed-source",
      name: "Keyed Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://keyed.example/v1",
        auth: { OPENAI_API_KEY: "old-key" },
        modelCatalog: { models: [{ model: "old-catalog" }] },
      },
    };
    const plan = createDraftRoutingPlan([provider], [provider]);
    const usedRouteIds = new Set<string>();
    const route = normalizeCodexRouteForSave(
      {
        label: provider.name,
        targetProviderId: provider.id,
        match: { models: ["new-model"] },
      },
      0,
      usedRouteIds,
    );
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: route.id,
          routes: [route],
        },
      },
    };
    const props = {
      providers: [provider, routedPlan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: routedPlan.id,
      initialProviderId: routedPlan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };

    const { rerender } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));

    const providerWithNewKey: Provider = {
      ...provider,
      settingsConfig: {
        ...provider.settingsConfig,
        auth: { OPENAI_API_KEY: "new-key" },
      },
    };
    rerender(
      React.createElement(
        QueryClientProvider,
        {
          client: new QueryClient({
            defaultOptions: { queries: { retry: false } },
          }),
        },
        React.createElement(CodexRouterWorkspacePage, {
          ...props,
          providers: [providerWithNewKey, routedPlan],
        }),
      ),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));

    staleRefresh.resolve([{ id: "stale-model", ownedBy: null }]);
    await Promise.resolve();
    expect(
      vi
        .mocked(providersApi.update)
        .mock.calls.some(([savedProvider]) =>
          JSON.stringify(savedProvider.settingsConfig).includes("stale-model"),
        ),
    ).toBe(false);

    currentRefresh.resolve([
      { id: "old-catalog", ownedBy: null, contextWindow: 131072 },
    ]);
    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(
            ([savedProvider]) =>
              savedProvider.id === provider.id &&
              JSON.stringify(savedProvider.settingsConfig).includes("131072"),
          ),
      ).toBe(true),
    );
    expect(
      vi
        .mocked(providersApi.update)
        .mock.calls.some(([savedProvider]) =>
          JSON.stringify(savedProvider.settingsConfig).includes("stale-model"),
        ),
    ).toBe(false);
  });

  it("settles a provider refresh when the model fetch ipc never returns", async () => {
    vi.useFakeTimers();
    vi.mocked(fetchModelsForConfig).mockReturnValue(new Promise(() => {}));
    const provider: Provider = {
      id: "codex-timeout-source",
      name: "Timeout Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://timeout.example/v1",
        auth: { OPENAI_API_KEY: "key-timeout" },
        modelCatalog: { models: [{ model: "old-timeout" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(fetchModelsForConfig).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(
      screen.getByText(
        /Model catalog read or write did not complete: Operation failed/i,
      ),
    ).toBeInTheDocument();
  });

  it("settles timed-out provider saves and reconciles a later commit", async () => {
    vi.useFakeTimers();
    const saveRefresh = createDeferred<boolean>();
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "model-from-upstream", ownedBy: null },
    ]);
    vi.mocked(providersApi.update).mockReturnValue(saveRefresh.promise);
    const provider: Provider = {
      id: "codex-save-timeout-source",
      name: "Save Timeout Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://save-timeout.example/v1",
        auth: { OPENAI_API_KEY: "key-save-timeout" },
        modelCatalog: { models: [{ model: "old-save-timeout" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    const { queryClient } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(fetchModelsForConfig).toHaveBeenCalledTimes(1);
    expect(
      screen.getByText("Read 1 models; writing them to local configuration..."),
    ).toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(
      screen.getByText(
        /Model catalog read or write did not complete: Operation failed/i,
      ),
    ).toBeInTheDocument();

    expect(invalidate).not.toHaveBeenCalled();
    saveRefresh.resolve(true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(
      screen.queryByText("Read and updated 1 models."),
    ).not.toBeInTheDocument();
    expectInvalidatedQueryRoots(queryClient, invalidate, [
      ["providers", "codex"],
      ["codex-provider-adaptation-summaries"],
      ["orchestration", "projection"],
    ]);
  });

  it("refreshes visible route picker candidates after provider catalog save without parent refetch", async () => {
    const refresh = createDeferred<FetchedModel[]>();
    vi.mocked(fetchModelsForConfig).mockReturnValueOnce(refresh.promise);
    const provider: Provider = {
      id: "codex-empty-catalog-source",
      name: "Empty Catalog Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://empty-catalog.example/v1",
        auth: { OPENAI_API_KEY: "key-empty-catalog" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));
    expect(
      screen.getByText(
        /No model catalog found\. Save first, then add a catalog in the model source\./,
      ),
    ).toBeInTheDocument();

    refresh.resolve([{ id: "fresh-route-model", ownedBy: null }]);
    await waitFor(() =>
      expect(
        vi
          .mocked(providersApi.update)
          .mock.calls.some(
            ([savedProvider]) =>
              savedProvider.id === provider.id &&
              JSON.stringify(savedProvider.settingsConfig).includes(
                "fresh-route-model",
              ),
          ),
      ).toBe(true),
    );

    await waitFor(() =>
      expect(screen.getByText("fresh-route-model")).toBeInTheDocument(),
    );
    expect(
      screen.queryByText(
        /No model catalog found\. Save first, then add a catalog in the model source\./,
      ),
    ).not.toBeInTheDocument();
  });

  it("persists a successful empty remote catalog instead of retaining routable stale models", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([]);
    const source: Provider = {
      id: "empty-remote-source",
      name: "Empty Remote Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://empty.example/v1",
        auth: { OPENAI_API_KEY: "test-only-key" },
        config: 'model = "removed-model"\n',
        modelCatalog: {
          models: [{ model: "removed-model" }],
          spawnAgentModels: ["removed-model"],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const saved = vi.mocked(providersApi.update).mock.calls[0][0];
    expect(saved.id).toBe(source.id);
    expect(saved.settingsConfig.modelCatalog.models).toEqual([
      { model: "removed-model", enabled: false },
    ]);
    expect(saved.settingsConfig.modelCatalog.spawnAgentModels).toEqual([]);
    expect(saved.settingsConfig.config).not.toMatch(/^model\s*=/m);
    await screen.findByText("Read and updated 0 models.");
    await waitFor(() =>
      expect(
        screen.queryByText(/remote returned an empty list/),
      ).not.toBeInTheDocument(),
    );
  });

  it("preserves the saved catalog when OAuth fails and its fallback is empty", async () => {
    vi.mocked(fetchCodexOauthModels).mockRejectedValueOnce(
      new Error("offline"),
    );
    vi.mocked(fetchCodexOfficialFallbackModels).mockResolvedValueOnce([]);
    const source: Provider = {
      id: "failed-oauth-source",
      name: "Failed OAuth Source",
      category: "official",
      meta: {
        providerType: "codex_oauth",
        authBinding: {
          source: "managed_codex_oauth",
          accountId: "test-account",
        },
      },
      settingsConfig: {
        config: 'model = "saved-model"\n',
        modelCatalog: {
          models: [
            { model: "saved-model" },
            { model: "hidden-model", enabled: false },
          ],
          spawnAgentModels: ["saved-model"],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const snapshot = JSON.stringify(source);
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await screen.findByText(/the fallback official catalog also has no models/);
    expect(fetchCodexOauthModels).toHaveBeenCalledWith("test-account");
    expect(fetchCodexOfficialFallbackModels).toHaveBeenCalledOnce();
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(JSON.stringify(source)).toBe(snapshot);
  });

  it("skips public fallback when an OAuth catalog read times out before rejecting", async () => {
    vi.useFakeTimers();
    const oauthRead = createDeferred<FetchedModel[]>();
    vi.mocked(fetchCodexOauthModels).mockReturnValueOnce(oauthRead.promise);
    vi.mocked(fetchCodexOfficialFallbackModels).mockResolvedValueOnce([
      { id: "public-model", ownedBy: "openai" },
    ]);
    const source: Provider = {
      id: "timed-out-oauth-source",
      name: "Timed Out OAuth Source",
      category: "official",
      meta: { providerType: "codex_oauth" },
      settingsConfig: { modelCatalog: { models: [{ model: "saved-model" }] } },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(fetchCodexOauthModels).toHaveBeenCalledOnce();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    expect(
      screen.getByText(/Model catalog read or write did not complete/),
    ).toBeInTheDocument();

    await act(async () => {
      oauthRead.reject(new Error("offline"));
    });
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
    expect(providersApi.update).not.toHaveBeenCalled();
  });

  it.each(["failed", "empty"] as const)(
    "preserves authenticated models after a %s OAuth refresh uses public fallback",
    async (outcome) => {
      if (outcome === "failed") {
        vi.mocked(fetchCodexOauthModels).mockRejectedValueOnce(
          new Error("offline"),
        );
      } else {
        vi.mocked(fetchCodexOauthModels).mockResolvedValueOnce([]);
      }
      const authenticatedReasoning = {
        schemaVersion: 2 as const,
        supportStatus: "confirmed_supported" as const,
        controlKind: "graded" as const,
        supportedEfforts: ["high", "max"] as CodexReasoningEffort[],
        defaultEffort: "max" as const,
        disableAllowed: false,
        upstream: {
          format: "string" as const,
          parameter: "reasoning_effort" as const,
        },
        source: "provider" as const,
      };
      vi.mocked(fetchCodexOfficialFallbackModels).mockResolvedValueOnce([
        {
          id: "shared-model",
          ownedBy: null,
          reasoning: {
            ...authenticatedReasoning,
            supportedEfforts: ["high"],
            defaultEffort: "high",
            source: "official",
          },
        },
        { id: "public-model", ownedBy: null },
      ]);
      const source: Provider = {
        id: "oauth-fallback-source",
        name: "OAuth fallback source",
        category: "official",
        meta: { providerType: "codex_oauth" },
        settingsConfig: {
          config: 'model = "account-only-model"\n',
          modelCatalog: {
            models: [
              { model: "account-only-model" },
              { model: "shared-model", reasoning: authenticatedReasoning },
            ],
            spawnAgentModels: ["account-only-model"],
          },
        },
      };
      const plan = withEnabledProviderRoute(
        createDraftRoutingPlan([source], [source]),
        source,
      );
      renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "routes",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );

      await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
      const saved = vi.mocked(providersApi.update).mock.calls[0][0];
      expect(fetchCodexOfficialFallbackModels).toHaveBeenCalledOnce();
      expect(
        readIncludedCodexModelCatalog(saved).models.map((row) => row.model),
      ).toEqual(["account-only-model", "shared-model"]);
      expect(saved.settingsConfig.modelCatalog.models).toContainEqual(
        expect.objectContaining({
          model: "shared-model",
          reasoning: authenticatedReasoning,
        }),
      );
      expect(saved.settingsConfig.modelCatalog.models).toContainEqual(
        expect.objectContaining({ model: "public-model", enabled: false }),
      );
      expect(saved.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
        "account-only-model",
      ]);
      expect(saved.settingsConfig.config).toContain(
        'model = "account-only-model"',
      );
    },
  );

  it("repairs a removed source default during successful refresh without selecting an excluded model", () => {
    const source: Provider = {
      id: "source-default",
      name: "Source Default",
      settingsConfig: {
        config: 'model = "removed-model"\nmodel_reasoning_effort = "medium"\n',
        model_catalog: {
          models: [
            { model: "removed-model" },
            { model: "hidden-model", enabled: false },
            { model: "included-model" },
          ],
        },
      },
    };
    const saved = providerWithFetchedModelCatalog(source, [
      { id: "hidden-model", ownedBy: null },
      { id: "included-model", ownedBy: null },
    ]);
    expect(saved.settingsConfig.config).toBe(
      'model = "included-model"\nmodel_reasoning_effort = "medium"\n',
    );
    expect(saved.settingsConfig.modelCatalog.models[0]).toMatchObject({
      model: "removed-model",
      enabled: false,
    });
    expect(saved.settingsConfig.modelCatalog.models[1]).toMatchObject({
      model: "hidden-model",
      enabled: false,
    });
    expect(source.settingsConfig.config).toContain('model = "removed-model"');
  });

  it("updates the Provider catalog without mutating a stale MultiRouter projection", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "kept-model", ownedBy: null, contextWindow: 128000 },
      { id: "removed-model", ownedBy: null, contextWindow: 64000 },
    ]);
    const provider: Provider = {
      id: "codex-curated-source",
      name: "Curated Source",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://curated.example/v1",
        auth: { OPENAI_API_KEY: "key-curated" },
        modelCatalog: {
          models: [{ model: "kept-model" }],
          spawnAgentModels: ["kept-model", "removed-model"],
        },
      },
    };
    const plan = createDraftRoutingPlan([provider], [provider]);
    const route = normalizeCodexRouteForSave(
      {
        label: provider.name,
        targetProviderId: provider.id,
        match: { models: ["kept-model", "removed-model"] },
      },
      0,
      new Set<string>(),
    );
    const stalePlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        modelCatalog: {
          models: [{ model: "kept-model" }, { model: "removed-model" }],
          spawnAgentModels: ["removed-model"],
        },
        codexRouting: {
          enabled: true,
          defaultRouteId: route.id,
          routes: [route],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, stalePlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: stalePlan.id,
        initialProviderId: stalePlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(providersApi.update).toHaveBeenCalled());
    const savedProvider = vi
      .mocked(providersApi.update)
      .mock.calls.map(([saved]) => saved)
      .find((saved) => saved.id === provider.id)!;
    expect(savedProvider.settingsConfig.modelCatalog.models).toEqual([
      { model: "kept-model", contextWindow: 128000 },
      {
        model: "removed-model",
        upstreamModel: "removed-model",
        displayName: "removed-model",
        contextWindow: 64000,
        enabled: false,
      },
    ]);
    expect(savedProvider.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
      "kept-model",
    ]);

    expect(
      vi
        .mocked(providersApi.update)
        .mock.calls.some(([saved]) => saved.id === stalePlan.id),
    ).toBe(false);
  });

  it("opens the Codex add-source flow when route picker has no model sources", async () => {
    const onCreateProvider = vi.fn();
    const plan = createDraftRoutingPlan([], []);
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider,
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(screen.getByRole("button", { name: "Add model source" }));

    expect(onCreateProvider).toHaveBeenCalledTimes(1);
  });

  it("scrolls to the inline route picker after opening route editing", async () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });
    const provider: Provider = {
      id: "codex-qwen-scroll",
      name: "Qwen Scroll Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([provider], [provider]);
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Edit matching rules" }));

    await waitFor(() =>
      expect(scrollIntoView).toHaveBeenCalledWith({
        behavior: "smooth",
        block: "nearest",
      }),
    );
  });

  it("resets the workspace scroll position when jumping between multirouter tabs", async () => {
    const scrollTo = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollTo", {
      configurable: true,
      value: scrollTo,
    });
    const provider: Provider = {
      id: "codex-scroll-tab-source",
      name: "Scroll Tab Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([provider], [provider]);
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "overview",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    scrollTo.mockClear();
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "View link status" }));

    await waitFor(() => expect(scrollTo).toHaveBeenCalledWith(0, 0));
  });

  it("keeps a visible alias when route page refreshes provider models from upstream ids", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "gpt-5.5", ownedBy: null, contextWindow: 272000 },
    ]);
    const provider: Provider = {
      id: "codex-thirdparty-gpt",
      name: "Third-party GPT",
      category: "custom",
      settingsConfig: {
        baseUrl: "https://thirdparty.example/v1",
        auth: { OPENAI_API_KEY: "key-thirdparty" },
        modelCatalog: {
          models: [
            {
              model: "gpt-5.5-thirdparty",
              upstreamModel: "gpt-5.5",
              displayName: "Third-party GPT",
            },
          ],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(
        vi.mocked(providersApi.update).mock.calls.some(([savedProvider]) => {
          if (savedProvider.id !== provider.id) return false;
          return (
            JSON.stringify(savedProvider.settingsConfig.modelCatalog.models) ===
            JSON.stringify([
              {
                model: "gpt-5.5-thirdparty",
                upstreamModel: "gpt-5.5",
                displayName: "Third-party GPT",
                contextWindow: 272000,
              },
            ])
          );
        }),
      ).toBe(true),
    );
  });

  it("uses Volcengine OpenAPI when the routes page refreshes AgentPlan models", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "ark-code-latest", ownedBy: "volcengine", contextWindow: 262144 },
    ]);
    const provider: Provider = {
      id: "codex-volcengine-agentplan",
      name: "火山 AgentPlan",
      category: "custom",
      meta: {
        partnerPromotionKey: "volcengine_agentplan",
        usage_script: {
          enabled: true,
          language: "javascript",
          code: "",
          accessKeyId: "ak-route-refresh",
          secretAccessKey: "sk-route-refresh",
        },
      },
      settingsConfig: {
        baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
        auth: {},
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));
    expect(fetchModelsForConfig).toHaveBeenCalledWith(
      "https://ark.cn-beijing.volces.com/api/coding/v3",
      "",
      false,
      undefined,
      undefined,
      {
        action: "ListArkAgentPlanModel",
        accessKeyId: "ak-route-refresh",
        secretAccessKey: "sk-route-refresh",
      },
    );
    await waitFor(() =>
      expect(
        vi.mocked(providersApi.update).mock.calls.some(([savedProvider]) => {
          if (savedProvider.id !== provider.id) return false;
          return JSON.stringify(savedProvider.settingsConfig).includes(
            "ark-code-latest",
          );
        }),
      ).toBe(true),
    );
  });

  it("falls back to data-plane models for AgentPlan routes when AK/SK is missing but API Key exists", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "ark-code-latest", ownedBy: "volcengine", contextWindow: 262144 },
    ]);
    const provider: Provider = {
      id: "codex-volcengine-agentplan-api-key",
      name: "火山 AgentPlan",
      category: "custom",
      meta: {
        partnerPromotionKey: "volcengine_agentplan",
      },
      settingsConfig: {
        baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
        auth: { OPENAI_API_KEY: "sk-volc-route" },
        modelCatalog: { models: [] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([provider], [provider]),
      provider,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [provider, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(1));
    expect(fetchModelsForConfig).toHaveBeenCalledWith(
      "https://ark.cn-beijing.volces.com/api/coding/v3",
      "sk-volc-route",
      false,
      undefined,
      undefined,
      undefined,
    );
    await waitFor(() =>
      expect(
        vi.mocked(providersApi.update).mock.calls.some(([savedProvider]) => {
          if (savedProvider.id !== provider.id) return false;
          return JSON.stringify(savedProvider.settingsConfig).includes(
            "ark-code-latest",
          );
        }),
      ).toBe(true),
    );
  });

  it("does not force the workspace back to routes after the initial jump is consumed", async () => {
    const source: Provider = {
      id: "codex-qwen",
      name: "Qwen Local",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const providers = [source, plan];
    const props = {
      providers,
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "routes" as const,
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    };

    const { rerender } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, props),
    );

    expect(screen.getByRole("tab", { name: "Route rules" })).toHaveAttribute(
      "data-state",
      "active",
    );

    const user = userEvent.setup();
    const statusTab = screen.getByRole("tab", { name: "Status" });
    await user.click(statusTab);
    await waitFor(() =>
      expect(statusTab).toHaveAttribute("data-state", "active"),
    );

    rerender(
      React.createElement(
        QueryClientProvider,
        {
          client: new QueryClient({
            defaultOptions: { queries: { retry: false } },
          }),
        },
        React.createElement(CodexRouterWorkspacePage, {
          ...props,
          providers: [...providers],
        }),
      ),
    );

    await waitFor(() =>
      expect(statusTab).toHaveAttribute("data-state", "active"),
    );
  });

  function confirmedSubagentMutation(
    provider: Provider,
    status: "applied" | "not_required" | "pending_retry" = "not_required",
  ): CodexSubagentV2MutationProvider {
    return {
      ...provider,
      projection: { status },
      verification: {
        databasePersisted: true,
        roleFilesStatus: status === "applied" ? "verified" : status,
        roleFiles: [],
        activation: "restart_codex_and_start_new_session",
      },
    };
  }

  function createSubagentWorkspaceFixture() {
    const source: Provider = {
      id: "codex-deepseek",
      name: "DeepSeek",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "deepseek-v4-flash" },
            { model: "deepseek-v4-pro" },
            { model: "qwen3.8" },
          ],
        },
      },
    };
    const draftPlan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const plan: Provider = {
      ...draftPlan,
      settingsConfig: {
        ...draftPlan.settingsConfig,
        modelCatalog: {
          models: [
            { model: "deepseek-v4-pro" },
            { model: "deepseek-v4-flash" },
            { model: "qwen3.8" },
          ],
          spawnAgentModels: ["deepseek-v4-pro", "deepseek-v4-flash"],
        },
        codexRouting: {
          ...draftPlan.settingsConfig?.codexRouting,
          subagentVersion: "v2",
          spawnAgentModels: ["deepseek-v4-pro", "deepseek-v4-flash"],
          subagentV2: {
            schemaVersion: 1,
            selectionPolicy: "balanced",
            profiles: {
              "deepseek-v4-flash": {
                model: "deepseek-v4-flash",
                enabled: true,
                questionnaire: {
                  taskStrengths: ["repository_exploration"],
                  optimization: "speed",
                  writeScope: "read_only",
                  preference: "preferred",
                  reasoningEffort: "medium",
                },
              },
            },
          },
        },
      },
    };
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockImplementation(
      async (providerId, patch) =>
        confirmedSubagentMutation({
          ...plan,
          id: providerId,
          settingsConfig: {
            ...plan.settingsConfig,
            codexRouting: { ...plan.settingsConfig.codexRouting, ...patch },
          },
        }),
    );
    return { source, plan };
  }

  function renderSubagentWorkspace(source: Provider, plan: Provider) {
    return renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
  }

  it.each([
    "settings",
    "rules",
    "follow-all",
    "candidates",
    "protocol",
  ] as const)(
    "reconciles stale catalog references through the %s save path",
    async (action) => {
      const fixture = createSubagentWorkspaceFixture();
      const source: Provider = {
        ...fixture.source,
        settingsConfig: {
          ...fixture.source.settingsConfig,
          modelCatalog: {
            models: [
              { model: "deepseek-v4-pro" },
              { model: "deepseek-v4-flash", enabled: false },
              { model: "qwen3.8" },
            ],
          },
        },
      };
      const plan: Provider = {
        ...fixture.plan,
        settingsConfig: {
          ...fixture.plan.settingsConfig,
          config: 'model = "removed-model"\n',
          codexRouting: {
            ...fixture.plan.settingsConfig.codexRouting,
            modelOrder: ["removed-model", "deepseek-v4-pro"],
            routes: fixture.plan.settingsConfig.codexRouting.routes.map(
              (route: Record<string, unknown>) => ({
                ...route,
                modelSelection: {
                  mode: "include",
                  models: [
                    "deepseek-v4-pro",
                    "deepseek-v4-flash",
                    "removed-model",
                  ],
                },
                aliases: { stale: "removed-model" },
              }),
            ),
          },
        },
      };
      const snapshot = JSON.stringify({ source, plan });
      renderSubagentWorkspace(source, plan);
      const user = userEvent.setup();
      if (action === "settings") {
        await user.click(screen.getByRole("button", { name: "Rename" }));
        await user.click(screen.getByRole("button", { name: "Save settings" }));
      } else if (action === "rules") {
        await user.click(
          screen.getByRole("button", { name: "Edit matching rules" }),
        );
        await user.click(screen.getByRole("button", { name: "Save rules" }));
      } else if (action === "follow-all") {
        await user.click(
          screen.getByRole("button", {
            name: "Follow all models automatically",
          }),
        );
      } else {
        await user.click(screen.getByRole("tab", { name: "Sub-Agent" }));
        if (action === "candidates") {
          await user.click(
            screen.getByRole("button", {
              name: /deepseek-v4-pro Top five #1/i,
            }),
          );
        }
        await user.click(
          screen.getByRole("button", {
            name: action === "protocol" ? "Enable V1" : "Save ordering",
          }),
        );
      }

      if (action === "candidates" || action === "protocol") {
        await waitFor(() =>
          expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledOnce(),
        );
        expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledWith(
          plan.id,
          action === "protocol"
            ? { subagentVersion: "v1" }
            : { spawnAgentModels: [] },
        );
        expect(providersApi.update).not.toHaveBeenCalled();
        expect(JSON.stringify({ source, plan })).toBe(snapshot);
        return;
      }
      await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
      const saved = vi.mocked(providersApi.update).mock.calls[0][0];
      const routing = saved.settingsConfig.codexRouting;
      expect(saved.id).toBe(plan.id);
      expect(routing.routes[0].modelSelection).toEqual(
        action === "follow-all"
          ? { mode: "all" }
          : { mode: "include", models: ["deepseek-v4-pro"] },
      );
      expect(routing.routes[0].aliases).toEqual({});
      expect(routing.modelOrder).toEqual(["deepseek-v4-pro"]);
      expect(routing.spawnAgentModels).not.toContain("deepseek-v4-flash");
      expect(routing.subagentV2.profiles).not.toHaveProperty(
        "deepseek-v4-flash",
      );
      expect(saved.settingsConfig.config).toBe('model = "deepseek-v4-pro"\n');
      expect(saved.settingsConfig.modelCatalog).toBeUndefined();
      expect(JSON.stringify({ source, plan })).toBe(snapshot);
    },
  );

  it("disables an emptied include route and removes its default rather than broadening it to all", () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const hiddenSource: Provider = {
      ...source,
      settingsConfig: {
        ...source.settingsConfig,
        modelCatalog: {
          models: [{ model: "deepseek-v4-flash", enabled: false }],
        },
      },
    };
    const stalePlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        config:
          'model = "deepseek-v4-flash"\nmodel_reasoning_effort = "high"\n',
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          modelOrder: ["deepseek-v4-flash"],
          routes: plan.settingsConfig.codexRouting.routes.map(
            (route: Record<string, unknown>) => ({
              ...route,
              modelSelection: {
                mode: "include",
                models: ["deepseek-v4-flash"],
              },
            }),
          ),
        },
      },
    };
    const snapshot = JSON.stringify(stalePlan);
    const saved = reconcileCodexRoutingPlanForSave(
      stalePlan,
      new Map([[hiddenSource.id, hiddenSource]]),
    );
    expect(saved.settingsConfig.codexRouting.routes[0]).toMatchObject({
      enabled: false,
      modelSelection: { mode: "include", models: [] },
    });
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual([]);
    expect(saved.settingsConfig.codexRouting.spawnAgentModels).toEqual([]);
    expect(saved.settingsConfig.codexRouting.subagentV2.profiles).toEqual({});
    expect(saved.settingsConfig.config).toBe(
      'model_reasoning_effort = "high"\n',
    );
    expect(JSON.stringify(stalePlan)).toBe(snapshot);
  });

  it("moves Step 1: Configure V2 sub-agent models and capabilities into a dedicated top-level workspace tab", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    renderSubagentWorkspace(source, plan);

    expect(
      within(screen.getByRole("tablist"))
        .getAllByRole("tab")
        .map((tab) => tab.textContent?.trim()),
    ).toEqual([
      "Overview",
      "Model sources",
      "Route rules",
      "Model order",
      "Sub-Agent",
      "Status",
      "Test release",
    ]);
    expect(
      screen.queryByText(
        "Step 1: Configure V2 sub-agent models and capabilities",
      ),
    ).not.toBeInTheDocument();

    await userEvent
      .setup()
      .click(screen.getByRole("tab", { name: "Sub-Agent" }));
    expect(
      await screen.findByText(
        "Step 1: Configure V2 sub-agent models and capabilities",
      ),
    ).toBeInTheDocument();
  });

  it.each(["v1", "v2"] as const)(
    "projects a saved plan with omitted %s reasoning override as High without rewriting it",
    async (version) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting.subagentVersion = version;
      delete plan.settingsConfig.codexRouting.subagentReasoningEffort;
      const original = JSON.stringify(plan);
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toHaveValue("high");
      expect(providersApi.updateCodexSubagentPolicy).not.toHaveBeenCalled();
      expect(JSON.stringify(plan)).toBe(original);
    },
  );

  it.each([null, true, 7, { effort: "max" }, "HIGH"])(
    "does not display a malformed saved Sub-Agent override (%j) as High",
    async (malformed) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      Object.assign(plan.settingsConfig.codexRouting, {
        subagentReasoningEffort: malformed,
      });
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      const effort = screen.getByRole("combobox", {
        name: "All Sub-Agent reasoning effort",
      });
      expect(effort).toHaveValue("invalid");
      expect(providersApi.updateCodexSubagentPolicy).not.toHaveBeenCalled();
    },
  );

  it.each(["v1", "v2"] as const)(
    "exposes only Max and High as new Sub-Agent effort choices in %s",
    async (version) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting.subagentVersion = version;
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      const effort = screen.getByRole("combobox", {
        name: "All Sub-Agent reasoning effort",
      });
      expect(
        within(effort)
          .getAllByRole("option")
          .filter((option) => !(option as HTMLOptionElement).disabled)
          .map((option) => (option as HTMLOptionElement).value),
      ).toEqual(["profile", "high", "max"]);
      expect(providersApi.updateCodexSubagentPolicy).not.toHaveBeenCalled();
    },
  );

  it.each(["none", "minimal", "low", "medium", "xhigh", "ultra"] as const)(
    "preserves legacy saved Sub-Agent %s without offering it as a new choice",
    async (legacyEffort) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting.subagentReasoningEffort = legacyEffort;
      const original = JSON.stringify(plan);
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      const effort = screen.getByRole("combobox", {
        name: "All Sub-Agent reasoning effort",
      });
      expect(effort).toHaveValue(legacyEffort);
      const savedOption = within(effort)
        .getAllByRole("option")
        .find((option) => (option as HTMLOptionElement).value === legacyEffort);
      expect(savedOption).toBeDisabled();
      expect(providersApi.updateCodexSubagentPolicy).not.toHaveBeenCalled();
      await userEvent.selectOptions(effort, "max");
      await waitFor(() => expect(effort).toHaveValue("max"));
      expect(providersApi.updateCodexSubagentPolicy).toHaveBeenLastCalledWith(
        plan.id,
        { subagentReasoningEffort: "max" },
      );
      expect(JSON.stringify(plan)).toBe(original);
    },
  );

  it.each(["v1", "v2"] as const)(
    "toggles only Sub-Agent reasoning high, max, and profile settings in %s without rewriting profiles",
    async (version) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting = {
        ...plan.settingsConfig.codexRouting,
        subagentVersion: version,
        subagentReasoningEffort: "high",
        defaultReasoningEffort: "xhigh",
      };
      const original = JSON.stringify(plan);
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      const user = userEvent.setup();
      const effort = screen.getByRole("combobox", {
        name: "All Sub-Agent reasoning effort",
      });
      expect(effort).toHaveValue("high");

      const efforts = ["max", "high", "profile"] as const;
      for (const value of efforts) {
        await user.selectOptions(effort, value);
        await waitFor(() => expect(effort).toHaveValue(value));
        expect(providersApi.updateCodexSubagentPolicy).toHaveBeenLastCalledWith(
          plan.id,
          { subagentReasoningEffort: value },
        );
        expect(JSON.stringify(plan)).toBe(original);
      }
      expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledTimes(
        efforts.length,
      );
      expect(providersApi.update).not.toHaveBeenCalled();
      expect(
        screen.getByText(
          /High and Max apply where supported\. Choose Profile settings to use each Sub-Agent's saved policy\./,
        ),
      ).toBeInTheDocument();
      expect(
        screen.getByText(
          /restart Codex Desktop\/app-server and create a new session to reload the projected role settings/i,
        ),
      ).toBeInTheDocument();
    },
  );

  it("preserves the Sub-Agent reasoning choice when reading and saving unrelated plan settings", () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    plan.settingsConfig.codexRouting.subagentReasoningEffort = "high";
    expect(readCodexRouting(plan)?.subagentReasoningEffort).toBe("high");
    const saved = applyMultiRouterSettingsDraft(
      reconcileCodexRoutingPlanForSave(
        plan,
        new Map([
          [source.id, source],
          [plan.id, plan],
        ]),
      ),
      {
        name: plan.name,
        notes: "",
        enabled: true,
        hostedTools: { webSearch: false, imageGeneration: false },
      },
    );
    expect(saved.settingsConfig.codexRouting.subagentReasoningEffort).toBe(
      "high",
    );
  });

  it.each(["profile", "high", "max"] as const)(
    "reloads the explicit saved all-Sub-Agent %s choice after remount",
    async (effort) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting.subagentReasoningEffort = effort;
      const view = await renderSavedCatalogWorkspace(
        subagentWorkspaceElement(source, plan),
      );
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toHaveValue(effort);
      view.unmount();
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toHaveValue(effort);
    },
  );

  it.each(["resolve", "reject"] as const)(
    "isolates a late Sub-Agent reasoning %s from a newly selected plan",
    async (outcome) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      plan.settingsConfig.codexRouting.subagentReasoningEffort = "profile";
      const saving = createDeferred<Provider>();
      vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
        saving.promise,
      );
      const view = await renderSavedCatalogWorkspace(
        subagentWorkspaceElement(source, plan),
      );
      await userEvent.selectOptions(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
        "high",
      );
      expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledWith(
        plan.id,
        { subagentReasoningEffort: "high" },
      );
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toBeDisabled();
      const nextPlan: Provider = {
        ...plan,
        id: `${plan.id}-next`,
        name: "Next router",
        settingsConfig: {
          ...plan.settingsConfig,
          codexRouting: {
            ...plan.settingsConfig.codexRouting,
            subagentReasoningEffort: "max",
          },
        },
      };
      await view.rerenderSavedCatalogWorkspace(
        subagentWorkspaceElement(source, nextPlan),
      );
      await act(async () => {
        if (outcome === "resolve")
          saving.resolve(
            confirmedSubagentMutation({
              ...plan,
              settingsConfig: {
                ...plan.settingsConfig,
                codexRouting: {
                  ...plan.settingsConfig.codexRouting,
                  subagentReasoningEffort: "high",
                },
              },
            }),
          );
        else saving.reject(new Error("old plan reasoning save failed"));
        await saving.promise.catch(() => undefined);
      });
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toHaveValue("max");
      expect(
        screen.getByRole("combobox", {
          name: "All Sub-Agent reasoning effort",
        }),
      ).toBeEnabled();
      expect(
        screen.queryByText(/old plan reasoning save failed/),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByText(/Sub-Agent reasoning effort saved/),
      ).not.toBeInTheDocument();
    },
  );

  it("rejects a verified mutation response that did not save the requested Sub-Agent effort", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    plan.settingsConfig.codexRouting.subagentReasoningEffort = "high";
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockResolvedValueOnce(
      confirmedSubagentMutation(plan),
    );
    await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
    await userEvent.selectOptions(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
      "max",
    );
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toHaveValue("high");
    expect(
      screen.getByText(/codex_subagent_reasoning_not_saved/),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Sub-Agent reasoning effort saved/),
    ).not.toBeInTheDocument();
  });

  it("keeps a newer same-plan reasoning choice when an older mutation completes", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const saving = createDeferred<Provider>();
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      saving.promise,
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.selectOptions(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
      "max",
    );
    const updatedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          subagentReasoningEffort: "high",
        },
      },
    };
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, updatedPlan),
    );
    await act(async () => {
      saving.resolve(
        confirmedSubagentMutation({
          ...plan,
          settingsConfig: {
            ...plan.settingsConfig,
            codexRouting: {
              ...plan.settingsConfig.codexRouting,
              subagentReasoningEffort: "high",
            },
          },
        }),
      );
      await saving.promise;
    });
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toHaveValue("high");
    expect(
      screen.queryByText(/Sub-Agent reasoning effort saved/),
    ).not.toBeInTheDocument();
  });

  it("locks policy actions during a Sub-Agent reasoning write and preserves the prior choice on failure", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    plan.settingsConfig.codexRouting.subagentReasoningEffort = "high";
    const saving = createDeferred<Provider>();
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      saving.promise,
    );
    await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
    await userEvent.selectOptions(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
      "max",
    );
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Validate candidates" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /deepseek-v4-pro Top five #1/i }),
    ).toBeDisabled();
    await act(async () => {
      saving.reject(new Error("reasoning write rejected"));
      await saving.promise.catch(() => undefined);
    });
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toHaveValue("high");
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toBeEnabled();
    expect(
      screen.getByText(
        `Could not save Sub-Agent reasoning effort: ${workspaceErrorMessage(new Error("reasoning write rejected"))}`,
      ),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeEnabled();
  });

  it("renders the active protocol as disabled and the inactive protocol as actionable", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const existingRoutes = plan.settingsConfig?.codexRouting?.routes ?? [];
    const existingV2 = plan.settingsConfig?.codexRouting?.subagentV2;
    renderSubagentWorkspace(source, plan);
    const user = userEvent.setup();
    await user.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    const activeV2 = screen.getByRole("button", { name: "V2 enabled" });
    const inactiveV1 = screen.getByRole("button", { name: "Enable V1" });
    expect(activeV2).toBeDisabled();
    expect(activeV2).toHaveClass("bg-muted");
    expect(inactiveV1).toBeEnabled();
    expect(inactiveV1).toHaveClass("bg-blue-600");
    expect(inactiveV1.closest('[data-subagent-protocol="v1"]')).toHaveClass(
      "border-sky-200",
      "bg-sky-50/70",
      "dark:border-sky-500/40",
      "dark:bg-sky-950/20",
    );
    expect(activeV2.closest('[data-subagent-protocol="v2"]')).toHaveClass(
      "border-emerald-300",
      "bg-emerald-50",
      "dark:border-emerald-500/60",
      "dark:bg-emerald-500/10",
    );

    await user.click(inactiveV1);

    await waitFor(() =>
      expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledOnce(),
    );
    expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledWith(
      plan.id,
      {
        subagentVersion: "v1",
      },
    );
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(plan.settingsConfig?.codexRouting).toMatchObject({
      routes: existingRoutes,
      subagentV2: existingV2,
      spawnAgentModels: ["deepseek-v4-pro", "deepseek-v4-flash"],
    });
    expect(screen.getByRole("button", { name: "V1 enabled" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Enable V2" })).toBeEnabled();
    expect(
      screen.getByText(
        /after switching protocols, restart Codex Desktop\/app-server and create a new session/i,
      ),
    ).toBeInTheDocument();
    expect(
      screen.getAllByText(/V1 direct model override/).length,
    ).toBeGreaterThan(0);
    expect(
      screen.getByText("Top five draggable candidates"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Save ordering" }),
    ).toBeInTheDocument();
  });

  it("configures V2 capabilities before selecting and saving the shared advertised model order", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const existingRouting = plan.settingsConfig?.codexRouting;
    renderSubagentWorkspace(source, plan);
    const user = userEvent.setup();

    await user.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    const configureHeading = screen.getByText(
      "Step 1: Configure V2 sub-agent models and capabilities",
    );
    const orderHeading = screen.getByText(
      "Step 2: Choose the top five models shown in V2 tool instructions",
    );
    expect(
      configureHeading.compareDocumentPosition(orderHeading) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      screen.getByText("Top five draggable candidates"),
    ).toBeInTheDocument();

    expect(
      screen.getByRole("button", { name: "Drag qwen3.8" }),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await user.click(screen.getByRole("button", { name: "Save ordering" }));

    await waitFor(() =>
      expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledOnce(),
    );
    expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledWith(
      plan.id,
      {
        spawnAgentModels: ["deepseek-v4-pro", "qwen3.8"],
      },
    );
    expect(providersApi.update).not.toHaveBeenCalled();
    expect(plan.settingsConfig?.codexRouting).toBe(existingRouting);
  });

  function candidateDiagnostics(
    liveConfig: Partial<CodexMultiRouterDiagnostics["liveConfig"]> = {},
  ): CodexMultiRouterDiagnostics {
    return {
      generatedAt: "2026-11-13T00:00:00Z",
      ready: true,
      nextAction: "none",
      blockingIssues: [],
      warnings: [],
      checks: [],
      proxyStatus: {
        running: true,
        address: "127.0.0.1",
        port: 15721,
        active_connections: 0,
        total_requests: 0,
        success_requests: 0,
        failed_requests: 0,
        success_rate: 0,
        uptime_seconds: 0,
        current_provider: null,
        current_provider_id: null,
        last_request_at: null,
        last_error: null,
        failover_count: 0,
      },
      takeover: {
        claude: false,
        codex: true,
        gemini: false,
        grokbuild: false,
        opencode: false,
        openclaw: false,
        hermes: false,
      },
      liveConfig: {
        path: "C:/test/codex/config.toml",
        exists: true,
        configModifiedAt: null,
        parseError: null,
        modelProvider: "codex_model_router_v2",
        activeBaseUrl: null,
        openaiBaseUrl: null,
        providerBaseUrl: null,
        supportsWebsockets: false,
        wireApi: "responses",
        modelCatalogJson: null,
        modelCatalogPath: null,
        modelCatalogModifiedAt: null,
        modelCatalogModelCount: 0,
        modelCatalogFirstModels: [],
        spawnAgentVisibleModelLimit: 5,
        spawnAgentMissingPriorityModels: [],
        usesBuiltinOpenAIWithLocalBase: false,
        pointsToLocalProxy: true,
        ...liveConfig,
      },
      desktopRuntime: {
        running: false,
        appServerRunning: false,
        remoteDebuggingEnabled: false,
        remoteDebuggingPort: null,
        modelPickerPatchable: false,
        processCount: 0,
        appServerCount: 0,
        processes: [],
        newestAppServerStartedAt: null,
        mayHaveStaleModelCatalog: false,
        staleReason: null,
        detectionError: null,
      },
      routerLog: {
        path: "C:/test/codex/router.log",
        exists: false,
        totalScanned: 0,
        matchedScanned: 0,
        hasRecentRequest: false,
        latestRequestAt: null,
        latestError: null,
        latestHostedToolWarning: null,
        recentEvents: [],
      },
      routePlan: {
        providerId: null,
        providerName: null,
        exists: false,
        routingEnabled: false,
        routeCount: 0,
        enabledRouteCount: 0,
        defaultRouteId: null,
        routeSummaries: [],
      },
    };
  }

  function subagentWorkspaceElement(source: Provider, plan: Provider) {
    return React.createElement(CodexRouterWorkspacePage, {
      providers: [source, plan],
      isProxyRunning: true,
      isCodexTakeoverActive: true,
      activeProviderId: plan.id,
      initialProviderId: plan.id,
      initialTab: "subagents",
      onEditProvider: vi.fn(),
      onDeletePlan: vi.fn(),
      onCreateProvider: vi.fn(),
    });
  }

  it.each(["resolve", "reject"] as const)(
    "isolates a late protocol %s from a newly selected Sub-Agent plan",
    async (outcome) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      const switching = createDeferred<Provider>();
      vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
        switching.promise,
      );
      const invalidation = vi.spyOn(QueryClient.prototype, "invalidateQueries");
      const view = await renderSavedCatalogWorkspace(
        subagentWorkspaceElement(source, plan),
      );
      await userEvent.click(screen.getByRole("button", { name: "Enable V1" }));
      const nextPlan = { ...plan, id: `${plan.id}-next`, name: "Next router" };
      await view.rerenderSavedCatalogWorkspace(
        subagentWorkspaceElement(source, nextPlan),
      );

      expect(screen.getByRole("button", { name: "Enable V1" })).toBeEnabled();
      await act(async () => {
        if (outcome === "resolve")
          switching.resolve(confirmedSubagentMutation(plan));
        else switching.reject(new Error("old plan save failed"));
        await switching.promise.catch(() => undefined);
      });
      expect(screen.getByRole("button", { name: "V2 enabled" })).toBeDisabled();
      expect(
        screen.queryByText(/Saved V1 protocol settings/),
      ).not.toBeInTheDocument();
      expect(screen.queryByText(/Switch failed:/)).not.toBeInTheDocument();
      if (outcome === "resolve") {
        expectInvalidatedQueryRoots(view.queryClient, invalidation, [
          ["providers", "codex"],
        ]);
      }
      invalidation.mockRestore();
    },
  );

  it("keeps a new plan candidate draft when an old ordering save completes", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const saving = createDeferred<Provider>();
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      saving.promise,
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Save ordering" }),
    );
    const nextPlan: Provider = {
      ...plan,
      id: `${plan.id}-next`,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          spawnAgentModels: ["qwen3.8"],
        },
      },
    };
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, nextPlan),
    );
    await act(async () => {
      saving.resolve(confirmedSubagentMutation(plan));
      await saving.promise;
    });

    expect(
      screen.getByRole("button", { name: /qwen3.8 Top five #1/i }),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Saved 1 visible sub-agent/),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeEnabled();
  });

  it("discards late candidate diagnostics and resets its busy state on a plan change", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const validating =
      createDeferred<
        Awaited<ReturnType<typeof proxyApi.diagnoseCodexMultiRouter>>
      >();
    vi.mocked(proxyApi.diagnoseCodexMultiRouter).mockReturnValueOnce(
      validating.promise,
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Validate candidates" }),
    );
    const nextPlan = { ...plan, id: `${plan.id}-next` };
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, nextPlan),
    );
    expect(
      screen.getByRole("button", { name: "Validate candidates" }),
    ).toBeEnabled();
    await act(async () => {
      validating.resolve(
        candidateDiagnostics({
          spawnAgentVisibleModelLimit: 1,
          modelCatalogFirstModels: ["old-plan-observation"],
          spawnAgentMissingPriorityModels: ["old-plan-missing"],
        }),
      );
      await validating.promise;
    });

    expect(
      screen.getByText("Source: Configuration preview"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/old-plan-observation/)).not.toBeInTheDocument();
    expect(screen.queryByText(/old-plan-missing/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Validation passed:/)).not.toBeInTheDocument();
  });

  it.each(["not_required", "pending_retry"] as const)(
    "surfaces %s policy projection without claiming live file verification",
    async (status) => {
      const { source, plan } = createSubagentWorkspaceFixture();
      const result = confirmedSubagentMutation(plan, status);
      if (status === "pending_retry") {
        result.projection = {
          status,
          warning: {
            code: "codex_live_projection_pending_retry",
            message: "Live projection will retry automatically.",
          },
        };
      }
      vi.mocked(providersApi.updateCodexSubagentPolicy).mockResolvedValueOnce(
        result,
      );
      await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
      await userEvent.click(screen.getByRole("button", { name: "Enable V1" }));
      const notice = await screen.findByText(
        status === "pending_retry"
          ? "Database saved; Codex Agent file projection is pending an automatic retry"
          : "Database saved; the current plan is inactive, so the Codex Agent file was not changed",
      );
      expect(notice).toHaveClass("border-amber-200");
      expect(
        screen.queryByText(/file were written and read back successfully/),
      ).not.toBeInTheDocument();
      if (status === "pending_retry") {
        expect(
          screen.getByText("Live projection will retry automatically."),
        ).toBeInTheDocument();
      }
    },
  );

  it("rejects an unverified policy response without discarding the pending candidate draft", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    // Deliberately emulate an old backend response missing verification.
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockResolvedValueOnce(
      plan,
    );
    const invalidation = vi.spyOn(QueryClient.prototype, "invalidateQueries");
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Save ordering" }),
    );
    expect(await screen.findByText(/Save failed:/)).toBeInTheDocument();
    expect(
      screen.queryByText(/Saved [0-9]+ visible sub-agent/),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save ordering" })).toBeEnabled();
    expect(
      screen.getByRole("button", { name: /deepseek-v4-pro Top five #1/i }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    ).not.toBeInTheDocument();
    expectInvalidatedQueryRoots(view.queryClient, invalidation, [
      ["providers", "codex"],
    ]);
    invalidation.mockRestore();
  });

  it("clears completed diagnostics when the same plan receives newer canonical settings", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    vi.mocked(proxyApi.diagnoseCodexMultiRouter).mockResolvedValueOnce(
      candidateDiagnostics({
        modelCatalogFirstModels: ["deepseek-v4-pro", "deepseek-v4-flash"],
      }),
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Validate candidates" }),
    );
    expect(
      await screen.findByText("Source: Diagnostic observation"),
    ).toBeInTheDocument();
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, {
        ...plan,
        settingsConfig: {
          ...plan.settingsConfig,
          codexRouting: {
            ...plan.settingsConfig.codexRouting,
            spawnAgentModels: ["qwen3.8"],
          },
        },
      }),
    );
    expect(
      screen.getByText("Source: Configuration preview"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Validation passed:/)).not.toBeInTheDocument();
  });

  it("does not apply diagnostics for an externally replaced same-plan candidate selection", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const validating =
      createDeferred<
        Awaited<ReturnType<typeof proxyApi.diagnoseCodexMultiRouter>>
      >();
    vi.mocked(proxyApi.diagnoseCodexMultiRouter).mockReturnValueOnce(
      validating.promise,
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Validate candidates" }),
    );
    const updatedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          spawnAgentModels: ["qwen3.8"],
        },
      },
    };
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, updatedPlan),
    );
    await act(async () => {
      validating.resolve(
        candidateDiagnostics({
          spawnAgentVisibleModelLimit: 5,
          modelCatalogFirstModels: ["deepseek-v4-pro", "deepseek-v4-flash"],
          spawnAgentMissingPriorityModels: [],
        }),
      );
      await validating.promise;
    });
    expect(
      screen.getByRole("button", { name: /qwen3.8 Top five #1/i }),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Validation passed:/)).not.toBeInTheDocument();
    expect(
      screen.getByText("Source: Configuration preview"),
    ).toBeInTheDocument();
  });

  it("does not replace newer same-plan settings with an older save response", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const saving = createDeferred<Provider>();
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      saving.promise,
    );
    const view = await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, plan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Save ordering" }),
    );
    const savedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          spawnAgentModels: ["deepseek-v4-pro"],
        },
      },
    };
    const newerPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          spawnAgentModels: ["qwen3.8"],
        },
      },
    };
    await view.rerenderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, newerPlan),
    );
    await act(async () => {
      saving.resolve(confirmedSubagentMutation(savedPlan));
      await saving.promise;
    });
    expect(
      screen.getByRole("button", { name: /qwen3.8 Top five #1/i }),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Saved 1 visible sub-agent/),
    ).not.toBeInTheDocument();
  });

  it("serializes profile initialization with policy actions without losing an unsaved candidate draft", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const uninitializedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          subagentV2: undefined,
        },
      },
    };
    const initializing = createDeferred<Provider>();
    vi.mocked(codexSubagentV2Api.initializeProviderConfig).mockReturnValueOnce(
      initializing.promise,
    );
    await renderSavedCatalogWorkspace(
      subagentWorkspaceElement(source, uninitializedPlan),
    );
    await userEvent.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await userEvent.click(
      screen.getByRole("button", {
        name: "Initialize V2 sub-agent capabilities",
      }),
    );
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Save ordering" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Validate candidates" }),
    ).toBeDisabled();
    expect(providersApi.updateCodexSubagentPolicy).not.toHaveBeenCalled();
    await act(async () => {
      initializing.resolve(confirmedSubagentMutation(plan));
      await initializing.promise;
    });
    expect(screen.getByRole("button", { name: "Save ordering" })).toBeEnabled();
    expect(
      screen.getByRole("button", { name: /deepseek-v4-pro Top five #1/i }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    ).not.toBeInTheDocument();
  });

  it("locks same-plan candidate edits and protocol writes until ordering is saved", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const saving = createDeferred<Provider>();
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      saving.promise,
    );
    await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
    await userEvent.click(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    );
    await userEvent.click(
      screen.getByRole("button", { name: "Save ordering" }),
    );

    expect(screen.getByRole("button", { name: "Enable V1" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /deepseek-v4-pro Top five #1/i }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Drag deepseek-v4-pro" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Validate candidates" }),
    ).toBeDisabled();
    await act(async () => {
      saving.resolve(confirmedSubagentMutation(plan));
      await saving.promise;
    });
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeEnabled();
  });

  it("locks candidate edits while validating their captured window", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const validating =
      createDeferred<
        Awaited<ReturnType<typeof proxyApi.diagnoseCodexMultiRouter>>
      >();
    vi.mocked(proxyApi.diagnoseCodexMultiRouter).mockReturnValueOnce(
      validating.promise,
    );
    await renderSavedCatalogWorkspace(subagentWorkspaceElement(source, plan));
    await userEvent.click(
      screen.getByRole("button", { name: "Validate candidates" }),
    );
    expect(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Drag deepseek-v4-pro" }),
    ).toBeDisabled();
    await act(async () => {
      validating.reject(new Error("diagnostics unavailable"));
      await validating.promise.catch(() => undefined);
    });
    expect(
      screen.getByRole("button", { name: /deepseek-v4-flash Top five #2/i }),
    ).toBeEnabled();
  });

  it("keeps the previous protocol after a failed switch when the concurrency card also has an error", async () => {
    const { source, plan } = createSubagentWorkspaceFixture();
    const switching = createDeferred<Provider>();
    vi.mocked(codexSubagentConcurrencyApi.get).mockRejectedValueOnce(
      new Error("Concurrency setting unavailable"),
    );
    vi.mocked(providersApi.updateCodexSubagentPolicy).mockReturnValueOnce(
      switching.promise,
    );
    renderSubagentWorkspace(source, plan);
    const user = userEvent.setup();
    await user.click(screen.getByRole("tab", { name: "Sub-Agent" }));
    expect(
      await screen.findByText("Error: Concurrency setting unavailable"),
    ).toHaveAttribute("role", "alert");

    await user.click(screen.getByRole("button", { name: "Enable V1" }));
    expect(screen.getByRole("button", { name: "Switching…" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "V2 enabled" })).toBeDisabled();

    switching.reject(new Error("persist failed"));
    expect(
      await screen.findByText(
        "Switch failed:Operation failed. Check the current configuration or see the logs for details.",
      ),
    ).toHaveAttribute("role", "alert");
    expect(screen.getByRole("button", { name: "V2 enabled" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Enable V1" })).toBeEnabled();
    expect(
      screen.queryByText(/V1 direct model override/),
    ).not.toBeInTheDocument();
  });

  it("shows a missing V2 role model without hiding the routable role", async () => {
    const source: Provider = {
      id: "codex-deepseek-flash-only",
      name: "DeepSeek Flash only",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "deepseek-v4-flash" }],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    expect(screen.getByText("Routable")).toBeInTheDocument();
    expect(screen.getByText("Missing from catalog")).toBeInTheDocument();
  });

  it("recognizes alias-suffixed flash/pro role models as routable", async () => {
    const source: Provider = {
      id: "codex-deepseek-alias",
      name: "DeepSeek alias",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "DeepSeek-V4-Flash-DeepSeek" },
            { model: "DeepSeek-V4-Pro-DeepSeek" },
            { model: "deepseek-v4-flash-vision-exp" },
          ],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    expect(screen.getAllByText("Routable")).toHaveLength(2);
    expect(screen.queryByText("Missing from catalog")).not.toBeInTheDocument();
  });

  it("treats the official deepseek-flash/deepseek-pro slugs as the role models", async () => {
    const source: Provider = {
      id: "codex-deepseek-official-slugs",
      name: "DeepSeek official slugs",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "deepseek-flash" }, { model: "deepseek-pro" }],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    expect(screen.getAllByText("Routable")).toHaveLength(2);
    expect(screen.queryByText("Missing from catalog")).not.toBeInTheDocument();
  });

  it("keeps the missing badge for the pro role when only the flash alias exists", async () => {
    const source: Provider = {
      id: "codex-deepseek-flash-alias-only",
      name: "DeepSeek flash alias only",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "deepseek-flash" }],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent.click(screen.getByRole("tab", { name: "Sub-Agent" }));

    expect(screen.getByText("Routable")).toBeInTheDocument();
    expect(screen.getByText("Missing from catalog")).toBeInTheDocument();
  });

  it("exposes a delete action for routing plans inside the workspace", async () => {
    const source: Provider = {
      id: "codex-qwen",
      name: "Qwen Local",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const onDeletePlan = vi.fn();

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan,
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent
      .setup()
      .click(screen.getAllByRole("button", { name: "Delete" })[0]);

    expect(onDeletePlan).toHaveBeenCalledWith(plan);
  });

  it("creates a real routing plan instead of a plain model source", () => {
    const openai: Provider = {
      id: "codex-openai",
      name: "OpenAI",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-5.4-mini",
              displayName: "GPT 5.4 Mini",
              contextWindow: 128000,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_responses" },
    };
    const qwen: Provider = {
      id: "codex-qwen",
      name: "Qwen Local",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "qwen3.6",
              displayName: "Qwen 3.6",
              contextWindow: 262144,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };

    const plan = createDraftRoutingPlan([openai, qwen], [openai, qwen]);

    expect(plan.id).toBe("codex-multirouter");
    expect(isRoutingPlan(plan)).toBe(true);
    expect(plan.settingsConfig.base_url).toBe("http://127.0.0.1:15721/v1");
    expect(plan.settingsConfig.baseUrl).toBe("http://127.0.0.1:15721/v1");
    expect(readCodexRouting(plan)?.enabled).toBe(true);
    expect(readCodexRouting(plan)?.routes).toEqual([]);
    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(plan.settingsConfig.codexRouting).toMatchObject({
      schemaVersion: 2,
      spawnAgentModels: ["gpt-5.4-mini", "qwen3.6"],
    });
  });

  it("preserves catalog upstream models when creating and rebuilding routing plans", () => {
    const thirdParty: Provider = {
      id: "codex-thirdparty-gpt",
      name: "Third-party GPT",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-5.5-thirdparty",
              upstreamModel: "gpt-5.5",
              displayName: "Third-party GPT",
              contextWindow: 272000,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_responses" },
    };

    const plan = createDraftRoutingPlan([thirdParty], [thirdParty]);
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: thirdParty.name,
          targetProviderId: thirdParty.id,
          match: { models: ["gpt-5.5-thirdparty"], prefixes: [] },
        },
        0,
        new Set<string>(),
      ),
    ];

    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(
      buildModelCatalogForRoutes(
        plan,
        routes,
        new Map([[thirdParty.id, thirdParty]]),
      ).models,
    ).toEqual([
      {
        model: "gpt-5.5-thirdparty",
        upstreamModel: "gpt-5.5",
        displayName: "Third-party GPT",
        contextWindow: 272000,
        apiFormat: "openai_responses",
        apiFormatSource: "provider",
        providerName: thirdParty.name,
        targetProviderId: thirdParty.id,
      },
    ]);
  });

  it("prunes outdated releases only for an explicit model-order reset", () => {
    const source: Provider = {
      id: "catalog-source",
      name: "Catalog source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "gpt-5.4" },
            { model: "gpt-5.5" },
            { model: "custom-alias" },
          ],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const route = {
      id: "catalog-route",
      enabled: true,
      targetProviderId: source.id,
      modelSelection: { mode: "all" as const },
      match: { models: [], prefixes: [] },
    };
    const providers = new Map([[source.id, source]]);

    expect(
      buildModelCatalogForRoutes(plan, [route], providers).models.map(
        (model) => model.model,
      ),
    ).toEqual(["gpt-5.4", "gpt-5.5", "custom-alias"]);
    const resetCatalog = buildModelCatalogForRoutes(plan, [route], providers, {
      pruneOutdatedModels: true,
    });
    expect(resetCatalog.models.map((model) => model.model)).toEqual([
      "gpt-5.5",
      "custom-alias",
    ]);
  });

  it("aliases duplicate provider models when saving manual multirouter routes", async () => {
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
      meta: { apiFormat: "openai_responses" },
    };
    const relay: Provider = {
      id: "codex-relay-gpt",
      name: "Relay GPT",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-5.5",
              displayName: "Relay GPT 5.5",
              upstreamModel: "gpt-5.5",
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };
    const plan = createDraftRoutingPlan([official, relay], [official, relay]);
    const officialRoute = normalizeCodexRouteForSave(
      {
        label: official.name,
        targetProviderId: official.id,
        match: { models: ["gpt-5.5"], prefixes: ["gpt"] },
        upstream: { apiFormat: "openai_responses" },
      },
      0,
      new Set<string>(),
    );
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            serializeCodexRouteV2(
              { ...officialRoute, modelSelection: { mode: "all" } },
              0,
            ),
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [official, relay, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(screen.getByRole("button", { name: "Enabled" }));
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => expect(providersApi.update).toHaveBeenCalled());
    const updateCalls = vi.mocked(providersApi.update).mock.calls;
    const savedPlan = updateCalls[updateCalls.length - 1]?.[0] as Provider;
    const savedRoutes = readCodexRouting(savedPlan)?.routes ?? [];
    const relayRoute = savedRoutes.find(
      (route) => route.targetProviderId === relay.id,
    );

    expect(savedPlan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(relayRoute?.modelSelection).toEqual({ mode: "all" });
    expect(relayRoute?.aliases).toEqual({
      "gpt-5.5-relay-gpt": "gpt-5.5",
    });
  });

  it("repairs duplicate exact route models before saving manual routes", () => {
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
      meta: { apiFormat: "openai_responses" },
    };
    const relay: Provider = {
      id: "codex-relay-gpt",
      name: "Relay GPT",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-5.5-relay-gpt",
              displayName: "Relay GPT 5.5",
              upstreamModel: "gpt-5.5",
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };
    const plan = createDraftRoutingPlan([official, relay], [official, relay]);
    const usedRouteIds = new Set<string>();
    const badRoutes = [
      normalizeCodexRouteForSave(
        {
          id: "router-official",
          label: official.name,
          targetProviderId: official.id,
          match: { models: ["gpt-5.5"], prefixes: ["gpt"] },
          upstream: { apiFormat: "openai_responses" },
        },
        0,
        usedRouteIds,
      ),
      normalizeCodexRouteForSave(
        {
          id: "router-relay",
          label: relay.name,
          targetProviderId: relay.id,
          match: { models: ["gpt-5.5"], prefixes: ["gpt"] },
          upstream: { apiFormat: "openai_chat" },
        },
        1,
        usedRouteIds,
      ),
    ];

    const normalizedRoutes = normalizeCodexRoutesForVisibleModelAliases(
      plan,
      badRoutes,
      new Map([
        [official.id, official],
        [relay.id, relay],
      ]),
    );
    const catalog = buildModelCatalogForRoutes(
      plan,
      normalizedRoutes,
      new Map([
        [official.id, official],
        [relay.id, relay],
      ]),
    );

    expect(normalizedRoutes[0].match?.models).toEqual(["gpt-5.5"]);
    expect(normalizedRoutes[1].match?.models).toEqual(["gpt-5.5-relay-gpt"]);
    expect(normalizedRoutes[1].upstream?.modelMap).toEqual({
      "gpt-5.5-relay-gpt": "gpt-5.5",
    });
    expect(catalog.models.map((model) => model.model)).toEqual([
      "gpt-5.5",
      "gpt-5.5-relay-gpt",
    ]);
  });

  it("maps generated key-group aliases to their exact source rows instead of cloning shared-wire metadata", () => {
    const source: Provider = {
      id: "grouped-route-source",
      name: "Grouped Route Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "wire--ccg-a",
              upstreamModel: "wire",
              apiKeyGroupId: "a",
              apiKeyGroupGenerated: true,
            },
            {
              model: "wire--ccg-b",
              upstreamModel: "wire",
              apiKeyGroupId: "b",
              apiKeyGroupGenerated: true,
            },
          ],
        },
      },
    };
    const plan: Provider = {
      ...createDraftRoutingPlan([source], [source]),
      settingsConfig: {
        ...createDraftRoutingPlan([source], [source]).settingsConfig,
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "grouped-route",
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "all" },
              aliases: {
                "wire--ccg-a": "wire",
                "wire--ccg-b": "wire",
              },
            },
          ],
        },
      },
    };
    const catalog = buildModelCatalogForRoutes(
      plan,
      readCodexRouting(plan)?.routes ?? [],
      new Map([[source.id, source]]),
    );
    expect(catalog.models).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          model: "wire--ccg-a",
          upstreamModel: "wire",
          apiKeyGroupId: "a",
          apiKeyGroupGenerated: true,
        }),
        expect.objectContaining({
          model: "wire--ccg-b",
          upstreamModel: "wire",
          apiKeyGroupId: "b",
          apiKeyGroupGenerated: true,
        }),
      ]),
    );
  });

  it.each(["disabled", "outside include"] as const)(
    "does not resurrect a generated key-group alias from its shared-wire sibling when its public row is %s",
    (unavailable) => {
      const source: Provider = {
        id: "grouped-route-source",
        name: "Grouped Route Source",
        category: "custom",
        settingsConfig: {
          modelCatalog: {
            models: [
              {
                model: "wire--ccg-a",
                upstreamModel: "wire",
                apiKeyGroupId: "a",
                apiKeyGroupGenerated: true,
                ...(unavailable === "disabled" ? { enabled: false } : {}),
              },
              {
                model: "wire--ccg-b",
                upstreamModel: "wire",
                apiKeyGroupId: "b",
                apiKeyGroupGenerated: true,
              },
            ],
          },
        },
      };
      const draft = createDraftRoutingPlan([source], [source]);
      const plan: Provider = {
        ...draft,
        settingsConfig: {
          ...draft.settingsConfig,
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            routes: [
              {
                id: "grouped-route",
                enabled: true,
                targetProviderId: source.id,
                modelSelection:
                  unavailable === "disabled"
                    ? { mode: "all" }
                    : { mode: "include", models: ["wire--ccg-b"] },
                aliases: {
                  "wire--ccg-a": "wire",
                  "wire--ccg-b": "wire",
                },
              },
            ],
          },
        },
      };
      const catalog = buildModelCatalogForRoutes(
        plan,
        readCodexRouting(plan)?.routes ?? [],
        new Map([[source.id, source]]),
      );

      expect(catalog.models).toEqual([
        expect.objectContaining({
          model: "wire--ccg-b",
          upstreamModel: "wire",
          apiKeyGroupId: "b",
          apiKeyGroupGenerated: true,
        }),
      ]);
    },
  );
  describe("catalog public identity ownership", () => {
    it.each(
      ["enabled", "disabled", "absent", "ambiguous"].flatMap((state) =>
        [false, true].map((reverse) => ({ state, reverse })),
      ),
    )(
      "projects and reconciles a closed public include ($state, reverse=$reverse)",
      ({ state, reverse }) => {
        const models: CodexCatalogModel[] = [
          ...(state === "enabled" || state === "disabled"
            ? [
                {
                  model: "public",
                  upstreamModel: "wire-public",
                  ...(state === "disabled" ? { enabled: false } : {}),
                },
              ]
            : []),
          { model: "sibling", upstreamModel: "public" },
          ...(state === "ambiguous"
            ? [{ model: "second-sibling", upstreamModel: "public" }]
            : []),
        ];
        if (reverse) models.reverse();
        const source: Provider = {
          id: "identity-source",
          name: "Identity source",
          category: "custom",
          settingsConfig: { modelCatalog: { models } },
        };
        const draft = createDraftRoutingPlan([source], [source]);
        const plan: Provider = {
          ...draft,
          settingsConfig: {
            ...draft.settingsConfig,
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              routes: [
                {
                  id: "selected",
                  enabled: true,
                  targetProviderId: source.id,
                  modelSelection: { mode: "include", models: ["public"] },
                },
              ],
            },
          },
        };
        const sources = new Map([[source.id, source]]);
        const projected = buildModelCatalogForRoutes(
          plan,
          readCodexRouting(plan)?.routes ?? [],
          sources,
        );
        expect(projected.models.map((model) => model.model)).toEqual(
          state === "enabled"
            ? ["public"]
            : state === "absent"
              ? ["sibling"]
              : [],
        );
        const reconciled = reconcileCodexRoutingPlanForSave(plan, sources);
        expect(
          readCodexRouting(reconciled)?.routes?.[0]?.modelSelection,
        ).toEqual({
          mode: "include",
          models: state === "enabled" || state === "absent" ? ["public"] : [],
        });
        if (state === "disabled" || state === "ambiguous") {
          expect(readCodexRouting(reconciled)?.routes?.[0]?.enabled).toBe(
            false,
          );
        }
      },
    );
  });

  it("does not use a stale Router catalog to rewrite schema v2 route policy", () => {
    const source: Provider = {
      id: "relay",
      name: "Relay",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "new-visible",
              upstreamModel: "canonical-model",
            },
          ],
        },
      },
    };
    const plan: Provider = {
      id: "router",
      name: "Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [],
        },
        modelCatalog: {
          models: [
            {
              model: "old-visible",
              upstreamModel: "canonical-model",
            },
          ],
        },
      },
    };
    const routes = [
      {
        id: "relay-route",
        enabled: true,
        targetProviderId: source.id,
        modelSelection: { mode: "include", models: ["old-visible"] },
        match: { models: ["old-visible"], prefixes: [] },
      },
    ] satisfies Parameters<
      typeof normalizeCodexRoutesForVisibleModelAliases
    >[1];

    const normalized = normalizeCodexRoutesForVisibleModelAliases(
      plan,
      routes,
      new Map([[source.id, source]]),
    );

    expect(normalized[0].match?.models).toEqual(["old-visible"]);
    expect(normalized[0].aliases ?? {}).toEqual({});
    expect(normalized[0].upstream?.modelMap).toBeUndefined();
  });

  it("treats an explicitly empty target catalog as authoritative", () => {
    const source: Provider = {
      id: "empty-catalog-source",
      name: "Empty Catalog Source",
      category: "custom",
      settingsConfig: {
        model: "stale-top-level-model",
        modelCatalog: { models: [] },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const routes = [
      {
        id: "empty-source-route",
        enabled: true,
        targetProviderId: source.id,
        modelSelection: { mode: "all" },
        match: {
          models: ["stale-top-level-model"],
          prefixes: ["stale-"],
        },
      },
    ] satisfies Parameters<typeof buildModelCatalogForRoutes>[1];

    const rebuilt = buildModelCatalogForRoutes(
      plan,
      routes,
      new Map([[source.id, source]]),
    );

    expect(rebuilt.models).toEqual([]);
  });

  it("projects every Provider model capability with model overrides taking precedence", () => {
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        contextWindow: 400000,
        inputModalities: ["text", "image"],
        codexCache: {
          cacheMode: "openai_prompt_cache",
          supportsPromptCacheKey: true,
        },
        reasoning: {
          supported: true,
          supportedEfforts: ["low", "medium", "high"],
          disableAllowed: false,
          upstream: { format: "none", parameter: "none" },
        },
        modelCatalog: {
          models: [
            {
              model: "gpt-5.6-luna",
              contextWindow: 272000,
              apiFormat: "openai_responses",
              supportsParallelToolCalls: true,
              baseInstructions: "Use the Provider model instructions.",
              codexUltra: { enabled: true, providerEffort: "max" },
              reasoning: {
                supported: true,
                supportedEfforts: ["low", "medium", "high", "xhigh", "max"],
                disableAllowed: false,
                upstream: { format: "none", parameter: "none" },
              },
            },
          ],
        },
      },
      meta: { apiFormat: "openai_responses" },
    };
    const plan: Provider = {
      id: "codex-multirouter",
      name: "MultiRouter",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          routes: [
            {
              id: "official",
              enabled: true,
              targetProviderId: official.id,
              modelSelection: { mode: "all" },
            },
          ],
        },
      },
    };

    const catalog = buildModelCatalogForRoutes(
      plan,
      readCodexRouting(plan)?.routes ?? [],
      new Map([[official.id, official]]),
    );

    expect(
      catalog.models.find((model) => model.model === "gpt-5.6-luna")?.reasoning
        ?.supportedEfforts,
    ).toContain("max");
    expect(
      catalog.models.find((model) => model.model === "gpt-5.6-luna"),
    ).toEqual(
      expect.objectContaining({
        contextWindow: 272000,
        inputModalities: ["text", "image"],
        apiFormat: "openai_responses",
        supportsParallelToolCalls: true,
        baseInstructions: "Use the Provider model instructions.",
        codexCache: {
          cacheMode: "openai_prompt_cache",
          supportsPromptCacheKey: true,
        },
        codexUltra: { enabled: true, providerEffort: "max" },
      }),
    );
  });

  it("does not expose provider catalog models that no saved route can match", () => {
    const official: Provider = {
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
      meta: { apiFormat: "openai_responses" },
    };
    const longnows: Provider = {
      id: "codex-longnows",
      name: "LongNows",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "claude-opus-4-8", contextWindow: 200000 },
            {
              model: "gpt-5.5-longnows-gpt",
              upstreamModel: "gpt-5.5",
              displayName: "LongNows GPT",
              contextWindow: 272000,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };
    const plan = createDraftRoutingPlan(
      [official, longnows],
      [official, longnows],
    );
    const routes = [
      normalizeCodexRouteForSave(
        {
          id: "router-codex-official",
          label: official.name,
          targetProviderId: official.id,
          match: { models: ["gpt-5.5"], prefixes: ["gpt"] },
          upstream: { apiFormat: "openai_responses" },
        },
        0,
        new Set<string>(),
      ),
      normalizeCodexRouteForSave(
        {
          id: "router-longnows-claude",
          label: longnows.name,
          targetProviderId: longnows.id,
          match: { models: ["claude-opus-4-8"], prefixes: ["claude"] },
          upstream: { apiFormat: "openai_chat" },
        },
        1,
        new Set<string>(),
      ),
    ];

    const catalog = buildModelCatalogForRoutes(
      plan,
      routes,
      new Map([
        [official.id, official],
        [longnows.id, longnows],
      ]),
    );

    expect(catalog.models.map((model) => model.model)).toEqual([
      "gpt-5.5",
      "claude-opus-4-8",
    ]);
    expect(
      catalog.models.find((model) => model.model === "gpt-5.5-longnows-gpt"),
    ).toBeUndefined();
  });

  it("reads legacy array codexRouting without clearing routes", () => {
    const plan: Provider = {
      id: "codex-multirouter",
      name: "Codex GPT + DeepSeek 自动路由",
      category: "custom",
      settingsConfig: {
        codexRouting: [
          {
            id: "router-codex-official",
            label: "OpenAI Official",
            providerId: "codex-official",
            models: ["gpt-5.5"],
          },
          {
            id: "router-deepseek",
            label: "DeepSeek",
            providerId: "codex-deepseek",
            modelPrefixes: ["deepseek-"],
          },
        ],
      },
    };

    const routing = readCodexRouting(plan);

    expect(isRoutingPlan(plan)).toBe(true);
    expect(routing?.enabled).toBe(true);
    expect(routing?.routes).toHaveLength(2);
    expect(routing?.routes?.[0].id).toBe("router-codex-official");
    expect(routing?.routes?.[0].targetProviderId).toBe("codex-official");
    expect(routing?.routes?.[0].match?.models).toEqual(["gpt-5.5"]);
    expect(routing?.routes?.[1].match?.prefixes).toEqual(["deepseek-"]);
  });

  it("keeps legacy provider references and dedupes equivalent route candidates", () => {
    const deepseek: Provider = {
      id: "deepseek",
      name: "DeepSeek",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "deepseek-v4-flash" }],
        },
      },
    };
    const plan: Provider = {
      id: "codex-multirouter",
      name: "Legacy Router",
      category: "custom",
      settingsConfig: {
        codexRouting: [
          {
            id: "legacy-deepseek",
            label: "DeepSeek",
            provider: "deepseek",
            models: ["deepseek-v4-flash"],
          },
          {
            id: "router-deepseek",
            label: "DeepSeek",
            targetProviderId: "deepseek",
            match: { models: ["deepseek-v4-flash"] },
          },
        ],
      },
    };

    const routes = readCodexRouting(plan)?.routes ?? [];
    const deduped = dedupeCodexRoutesBySemanticProvider(routes, [deepseek]);

    expect(routes[0].targetProviderId).toBe("deepseek");
    expect(deduped).toHaveLength(1);
    expect(deduped[0].id).toBe("legacy-deepseek");
  });

  it("normalizes selected router candidates into visible routes and catalog models", () => {
    const qwen: Provider = {
      id: "codex-qwen",
      name: "Qwen Local",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "qwen3.6",
              displayName: "Qwen 3.6",
              contextWindow: 262144,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };
    const deepseek: Provider = {
      id: "codex-deepseek",
      name: "DeepSeek",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "deepseek-v4-flash",
              contextWindow: 1000000,
              inputModalities: ["text"],
              textOnly: true,
              supportsImage: false,
            },
          ],
        },
      },
      meta: { apiFormat: "openai_chat" },
    };
    const plan = createDraftRoutingPlan([qwen, deepseek], [qwen, deepseek]);
    const usedRouteIds = new Set<string>();
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: "Qwen Local",
          targetProviderId: qwen.id,
          match: { models: ["qwen3.6"], prefixes: ["qwen"] },
          upstream: { apiFormat: "openai_chat" },
        },
        0,
        usedRouteIds,
      ),
      normalizeCodexRouteForSave(
        {
          label: "DeepSeek",
          targetProviderId: deepseek.id,
          match: { models: ["deepseek-v4-flash"], prefixes: ["deepseek"] },
          upstream: { apiFormat: "openai_chat" },
        },
        1,
        usedRouteIds,
      ),
    ];
    const savedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        modelCatalog: buildModelCatalogForRoutes(
          plan,
          routes,
          new Map([
            [qwen.id, qwen],
            [deepseek.id, deepseek],
          ]),
        ),
        codexRouting: {
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };

    expect(isRoutingPlan(savedPlan)).toBe(true);
    expect(readCodexRouting(savedPlan)?.routes).toHaveLength(2);
    expect(
      (readCodexRouting(savedPlan)?.routes ?? []).map((route) => route.id),
    ).toEqual(["codex-qwen", "codex-deepseek"]);
    expect(savedPlan.settingsConfig.modelCatalog.models).toEqual([
      {
        model: "qwen3.6",
        displayName: "Qwen 3.6",
        contextWindow: 262144,
        apiFormat: "openai_chat",
        apiFormatSource: "provider",
        providerName: qwen.name,
        targetProviderId: qwen.id,
      },
      {
        model: "deepseek-v4-flash",
        contextWindow: 1000000,
        inputModalities: ["text"],
        textOnly: true,
        supportsImage: false,
        apiFormat: "openai_chat",
        apiFormatSource: "provider",
        providerName: deepseek.name,
        targetProviderId: deepseek.id,
        capabilities: { inputModalities: ["text"], textOnly: true },
      },
    ]);
    expect(savedPlan.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
      "qwen3.6",
      "deepseek-v4-flash",
    ]);
  });

  it("adds and enables a new provider candidate without using select-all", async () => {
    const openai: Provider = {
      id: "codex-openai",
      name: "OpenAI Official",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    };
    const qwen: Provider = {
      id: "codex-qwen-local",
      name: "Qwen Local vLLM",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([openai, qwen], [openai, qwen]);
    const openaiRoute = normalizeCodexRouteForSave(
      {
        label: openai.name,
        targetProviderId: openai.id,
        match: { models: ["gpt-5.5"], prefixes: ["gpt"] },
      },
      0,
      new Set<string>(),
    );
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            serializeCodexRouteV2(
              { ...openaiRoute, modelSelection: { mode: "all" } },
              0,
            ),
          ],
        },
      },
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [openai, qwen, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "routes",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Edit matching rules" }),
    );
    await user.click(screen.getByRole("button", { name: "Enabled" }));
    await user.click(screen.getByRole("button", { name: "Save rules" }));

    await waitFor(() => expect(providersApi.update).toHaveBeenCalled());
    const updateCalls = vi.mocked(providersApi.update).mock.calls;
    const savedPlan = updateCalls[updateCalls.length - 1]?.[0];
    const savedRoutes = readCodexRouting(savedPlan as Provider)?.routes ?? [];
    const qwenRoute = savedRoutes.find(
      (route) => route.targetProviderId === qwen.id,
    );

    expect(savedRoutes).toHaveLength(2);
    expect(qwenRoute?.enabled).toBe(true);
    expect(qwenRoute?.modelSelection).toEqual({ mode: "all" });
  });

  it("rebuilds route catalog from current targets instead of keeping stale fallback models", () => {
    const qwen: Provider = {
      id: "codex-qwen-local",
      name: "Qwen Local vLLM",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "qwen3.6",
              displayName: "Qwen 3.6",
              contextWindow: 262144,
            },
          ],
        },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const stalePlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        modelCatalog: {
          models: [
            { model: "gpt-5.5" },
            { model: "gpt-5.4" },
            { model: "gpt-5.4-mini" },
            { model: "gpt-5.3-codex-spark" },
          ],
          spawnAgentModels: ["gpt-5.5", "gpt-5.4"],
        },
      },
    };
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: qwen.name,
          targetProviderId: qwen.id,
          match: { models: ["qwen3.6"], prefixes: ["qwen"] },
        },
        0,
        new Set<string>(),
      ),
    ];

    const rebuilt = buildModelCatalogForRoutes(
      stalePlan,
      routes,
      new Map([[qwen.id, qwen]]),
    );

    expect(rebuilt.models).toEqual([
      {
        model: "qwen3.6",
        displayName: "Qwen 3.6",
        contextWindow: 262144,
        apiFormatSource: "provider",
        providerName: qwen.name,
        targetProviderId: qwen.id,
      },
    ]);
    expect(rebuilt.spawnAgentModels).toEqual(["qwen3.6"]);
  });

  it("treats an explicit model selection as authoritative over stale match models", () => {
    const source: Provider = {
      id: "selection-source",
      name: "Selection Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "alpha" }, { model: "beta" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const route = {
      id: "selection-route",
      enabled: true,
      targetProviderId: source.id,
      modelSelection: { mode: "include" as const, models: ["alpha"] },
      match: { models: ["alpha", "beta"], prefixes: [""] },
    };

    expect(
      buildModelCatalogForRoutes(
        plan,
        [route],
        new Map([[source.id, source]]),
      ).models.map((model) => model.model),
    ).toEqual(["alpha"]);
  });

  it("projects only the current enabled provider catalog for automatic routes", () => {
    const source: Provider = {
      id: "automatic-source",
      name: "Automatic Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "alpha" }, { model: "beta", enabled: false }],
        },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const route = {
      id: "automatic-route",
      enabled: true,
      targetProviderId: source.id,
      modelSelection: { mode: "all" as const },
      match: { models: ["alpha", "beta", "removed"], prefixes: [""] },
    };

    expect(
      buildModelCatalogForRoutes(
        plan,
        [route],
        new Map([[source.id, source]]),
      ).models.map((model) => model.model),
    ).toEqual(["alpha"]);
  });

  it.each(["all", "include", "historical-alias"] as const)(
    "projects only selected, available aliases targeting upstream IDs (%s)",
    (mode) => {
      const source: Provider = {
        id: "upstream-alias-source",
        name: "Upstream Alias Source",
        settingsConfig: {
          modelCatalog: {
            models: [
              { model: "picker-model", upstreamModel: "wire-model" },
              {
                model: "hidden-model",
                upstreamModel: "wire-hidden",
                enabled: false,
              },
            ],
          },
        },
      };
      const plan: Provider = {
        ...createDraftRoutingPlan([source], [source]),
        settingsConfig: {
          config: 'model = "fast"\n',
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            modelOrder: ["fast"],
            spawnAgentModels: ["fast"],
            routes: [
              {
                id: "alias-route",
                targetProviderId: source.id,
                modelSelection:
                  mode === "all"
                    ? { mode }
                    : {
                        mode: "include",
                        models:
                          mode === "historical-alias"
                            ? ["FAST", "hidden", "removed"]
                            : ["picker-model"],
                      },
                aliases: {
                  fast: "WIRE-MODEL",
                  hidden: "wire-hidden",
                  removed: "wire-removed",
                },
              },
            ],
          },
        },
      };
      const providers = new Map([[source.id, source]]);
      const snapshot = JSON.stringify(plan);
      expect(projectCodexModelCatalog(plan, providers).models).toEqual([
        expect.objectContaining({ model: "fast", upstreamModel: "wire-model" }),
      ]);
      const saved = reconcileCodexRoutingPlanForSave(plan, providers);
      expect(saved.settingsConfig.codexRouting).toMatchObject({
        modelOrder: ["fast"],
        spawnAgentModels: ["fast"],
        routes: [{ aliases: { fast: "WIRE-MODEL" } }],
      });
      expect(
        saved.settingsConfig.codexRouting.routes[0].modelSelection,
      ).toEqual(
        mode === "all"
          ? { mode: "all" }
          : { mode: "include", models: ["picker-model"] },
      );
      expect(saved.settingsConfig.config).toBe('model = "fast"\n');
      expect(reconcileCodexRoutingPlanForSave(saved, providers)).toEqual(saved);
      expect(JSON.stringify(plan)).toBe(snapshot);
    },
  );

  describe("route checkbox canonical identity ownership", () => {
    it.each([false, true])(
      "keeps sibling selection separate from its public wire owner (reverse=%s)",
      async (reverse) => {
        const models = [
          { model: "public", upstreamModel: "wire-public" },
          { model: "sibling", upstreamModel: "public" },
        ];
        if (reverse) models.reverse();
        const source: Provider = {
          id: "checkbox-owner",
          name: "Checkbox owner",
          settingsConfig: { modelCatalog: { models } },
        };
        const draft = createDraftRoutingPlan([source], [source]);
        const plan: Provider = {
          ...draft,
          settingsConfig: {
            ...draft.settingsConfig,
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              routes: [
                {
                  id: "checkbox-route",
                  enabled: true,
                  targetProviderId: source.id,
                  modelSelection: { mode: "include", models: ["public"] },
                },
              ],
            },
          },
        };
        renderWorkspace(
          React.createElement(CodexRouterWorkspacePage, {
            providers: [source, plan],
            activeProviderId: plan.id,
            initialProviderId: plan.id,
            initialTab: "routes",
            isProxyRunning: true,
            isCodexTakeoverActive: true,
            onEditProvider: vi.fn(),
            onDeletePlan: vi.fn(),
            onCreateProvider: vi.fn(),
          }),
        );
        expect(
          screen.getByText("Connected 1/2 models; Not connected: sibling"),
        ).toBeVisible();
        await userEvent.click(
          screen.getByRole("button", { name: "Edit matching rules" }),
        );
        const publicCheckbox = screen.getByLabelText(
          "Select upstream models public",
        );
        const siblingCheckbox = screen.getByLabelText(
          "Select upstream models sibling",
        );
        expect(publicCheckbox).toBeChecked();
        expect(siblingCheckbox).not.toBeChecked();
        await userEvent.click(siblingCheckbox);
        expect(publicCheckbox).toBeChecked();
        expect(siblingCheckbox).toBeChecked();
        await userEvent.click(siblingCheckbox);
        expect(publicCheckbox).toBeChecked();
        expect(siblingCheckbox).not.toBeChecked();
        await userEvent.click(
          screen.getByRole("button", { name: "Save rules" }),
        );
        await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
        expect(vi.mocked(providersApi.update).mock.calls[0][0]).toHaveProperty(
          "settingsConfig.codexRouting.routes.0.modelSelection",
          { mode: "include", models: ["public"] },
        );
      },
    );

    it.each([false, true])(
      "does not report a disabled public selection as its enabled sibling (reverse=%s)",
      async (reverse) => {
        const models = [
          { model: "public", upstreamModel: "wire-public", enabled: false },
          { model: "sibling", upstreamModel: "public" },
        ];
        if (reverse) models.reverse();
        const source: Provider = {
          id: "checkbox-disabled",
          name: "Checkbox disabled",
          settingsConfig: { modelCatalog: { models } },
        };
        const draft = createDraftRoutingPlan([source], [source]);
        const plan: Provider = {
          ...draft,
          settingsConfig: {
            ...draft.settingsConfig,
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              routes: [
                {
                  id: "checkbox-route",
                  enabled: true,
                  targetProviderId: source.id,
                  modelSelection: { mode: "include", models: ["public"] },
                },
              ],
            },
          },
        };
        renderWorkspace(
          React.createElement(CodexRouterWorkspacePage, {
            providers: [source, plan],
            activeProviderId: plan.id,
            initialProviderId: plan.id,
            initialTab: "routes",
            isProxyRunning: true,
            isCodexTakeoverActive: true,
            onEditProvider: vi.fn(),
            onDeletePlan: vi.fn(),
            onCreateProvider: vi.fn(),
          }),
        );
        expect(
          screen.getByText(
            "Connected 0/1 models; Not connected: sibling; No longer available: public",
          ),
        ).toBeVisible();
        await userEvent.click(
          screen.getByRole("button", { name: "Edit matching rules" }),
        );
        expect(
          screen.getByLabelText("Select upstream models sibling"),
        ).not.toBeChecked();
        expect(
          screen.queryByLabelText("Select upstream models public"),
        ).not.toBeInTheDocument();
      },
    );
  });

  describe("routed candidate identity ownership", () => {
    it.each(
      ["enabled", "disabled", "absent", "ambiguous"].flatMap((state) =>
        [false, true].map((reverse) => ({ state, reverse })),
      ),
    )(
      "uses canonical include ownership ($state, reverse=$reverse)",
      ({ state, reverse }) => {
        const models: CodexCatalogModel[] = [
          ...(state === "enabled" || state === "disabled"
            ? [
                {
                  model: "public",
                  upstreamModel: "wire-public",
                  ...(state === "disabled" ? { enabled: false } : {}),
                },
              ]
            : []),
          { model: "sibling", upstreamModel: "public" },
          ...(state === "ambiguous"
            ? [{ model: "second-sibling", upstreamModel: "public" }]
            : []),
        ];
        if (reverse) models.reverse();
        const source: Provider = {
          id: "candidate-owner",
          name: "Candidate owner",
          settingsConfig: { modelCatalog: { models } },
        };
        const plan = createDraftRoutingPlan([], []);
        const route = {
          id: "owned-include",
          targetProviderId: source.id,
          modelSelection: { mode: "include" as const, models: ["public"] },
        };
        expect(
          collectRoutedCatalogModels(
            [{ provider: plan, index: 0, route }],
            models,
            new Map([[source.id, source]]),
          ),
        ).toEqual(
          state === "enabled"
            ? ["public"]
            : state === "absent"
              ? ["sibling"]
              : [],
        );
      },
    );

    it("does not revive a disabled public alias name from an enabled target", () => {
      const source: Provider = {
        id: "candidate-alias-owner",
        name: "Candidate alias owner",
        settingsConfig: {
          modelCatalog: {
            models: [{ model: "public", enabled: false }, { model: "sibling" }],
          },
        },
      };
      const route = {
        id: "owned-alias",
        targetProviderId: source.id,
        modelSelection: { mode: "all" as const },
        aliases: { public: "sibling" },
      };
      expect(
        collectRoutedCatalogModels(
          [{ provider: createDraftRoutingPlan([], []), index: 0, route }],
          [{ model: "public" }, { model: "sibling" }],
          new Map([[source.id, source]]),
        ),
      ).toEqual(["sibling"]);
    });
  });

  describe("saved Router catalog identity ownership", () => {
    function createQualifiedCatalogFixture() {
      const primary: Provider = {
        id: "primary-source",
        name: "Primary Source",
        settingsConfig: { modelCatalog: { models: [{ model: "shared" }] } },
      };
      const secondary: Provider = {
        id: "secondary-source",
        name: "Secondary Source",
        settingsConfig: {
          baseUrl: "https://secondary.invalid",
          modelCatalog: {
            models: [
              { model: "secondary-only" },
              { model: "shared", upstreamModel: "wire-secondary-shared" },
            ],
          },
        },
      };
      const draft = createDraftRoutingPlan([], []);
      const plan: Provider = {
        ...draft,
        settingsConfig: {
          ...draft.settingsConfig,
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            spawnAgentModels: ["shared"],
            routes: [primary, secondary].map((source) => ({
              id: source.id,
              label: source.name,
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "all" },
            })),
          },
        },
      };
      const catalog = savedRouterCatalog(plan.id, [
        {
          visibleModel: "shared",
          routeId: primary.id,
          targetProviderId: primary.id,
        },
        {
          visibleModel: "secondary-only",
          routeId: secondary.id,
          targetProviderId: secondary.id,
          routeLabel: secondary.name,
        },
        {
          visibleModel: "shared-secondary-source",
          canonicalModel: "shared",
          upstreamModel: "wire-secondary-shared",
          routeId: secondary.id,
          targetProviderId: secondary.id,
          routeLabel: secondary.name,
        },
      ]);
      catalog.modelCatalog.spawnAgentModels = ["shared"];
      vi.mocked(providersApi.getCodexMultiRouterModelCatalog).mockResolvedValue(
        catalog,
      );
      const workspace = (initialTab: "test" | "model-order" | "subagents") =>
        React.createElement(CodexRouterWorkspacePage, {
          providers: [primary, secondary, plan],
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab,
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        });
      return { plan, workspace };
    }

    it("suggests compiler-qualified model names and matches their owned routes", async () => {
      const { workspace } = createQualifiedCatalogFixture();
      renderWorkspace(workspace("test"));
      await userEvent.click(
        await screen.findByRole("button", { name: "shared-secondary-source" }),
      );
      await userEvent.click(
        screen.getByRole("button", { name: "Preview match" }),
      );
      expect(
        screen.getByText(/shared-secondary-source matches “Secondary Source”/),
      ).toBeVisible();
    });

    it("preserves compiler-qualified IDs when saving a model reorder", async () => {
      const { plan, workspace } = createQualifiedCatalogFixture();
      await renderSavedCatalogWorkspace(workspace("model-order"));

      expect(screen.getByRole("button", { name: "Drag shared" })).toBeVisible();
      await userEvent.click(
        screen.getByRole("button", {
          name: "Make shared-secondary-source the favorite model",
        }),
      );
      await userEvent.click(screen.getByRole("button", { name: "Save order" }));

      await waitFor(() =>
        expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledWith(
          expect.objectContaining({
            id: plan.id,
            settingsConfig: expect.objectContaining({
              codexRouting: expect.objectContaining({
                modelOrder: [
                  "shared",
                  "shared-secondary-source",
                  "secondary-only",
                ],
              }),
            }),
          }),
          plan,
        ),
      );
    });

    it("adds a compiler-qualified routed model to the saved Sub-Agent order", async () => {
      const { plan, workspace } = createQualifiedCatalogFixture();
      vi.mocked(providersApi.updateCodexSubagentPolicy).mockResolvedValueOnce(
        confirmedSubagentMutation({
          ...plan,
          settingsConfig: {
            ...plan.settingsConfig,
            codexRouting: {
              ...plan.settingsConfig.codexRouting,
              spawnAgentModels: ["shared", "shared-secondary-source"],
            },
          },
        }),
      );
      await renderSavedCatalogWorkspace(workspace("subagents"));

      await userEvent.click(screen.getByRole("tab", { name: "Routed" }));
      await userEvent.click(
        screen.getByRole("button", { name: "shared-secondary-source Add" }),
      );
      await userEvent.click(
        screen.getByRole("button", { name: "Save ordering" }),
      );

      await waitFor(() =>
        expect(providersApi.updateCodexSubagentPolicy).toHaveBeenCalledWith(
          plan.id,
          { spawnAgentModels: ["shared", "shared-secondary-source"] },
        ),
      );
    });

    it("drops previous matches and ignores superseded reads after provider catalog edits", async () => {
      const source: Provider = {
        id: "preview-refresh-source",
        name: "Preview refresh source",
        settingsConfig: {
          modelCatalog: { models: [{ model: "original-model" }] },
        },
      };
      const plan = withEnabledProviderRoute(
        createDraftRoutingPlan([source], [source]),
        source,
      );
      const routeId = plan.settingsConfig.codexRouting.routes[0].id;
      const catalogFor = (visibleModel: string) =>
        savedRouterCatalog(plan.id, [
          { visibleModel, routeId, targetProviderId: source.id },
        ]);
      const obsolete = createDeferred<CodexMultiRouterModelCatalog>();
      const fresh = createDeferred<CodexMultiRouterModelCatalog>();
      vi.mocked(providersApi.getCodexMultiRouterModelCatalog)
        .mockResolvedValueOnce(catalogFor("original-model"))
        .mockReturnValueOnce(obsolete.promise)
        .mockReturnValueOnce(fresh.promise);
      const workspace = (target: Provider) =>
        React.createElement(CodexRouterWorkspacePage, {
          providers: [target, plan],
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "test",
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        });
      const editedSource = (model: string) => ({
        ...source,
        settingsConfig: { modelCatalog: { models: [{ model }] } },
      });
      const view = renderWorkspace(workspace(source));
      await userEvent.click(
        await screen.findByRole("button", { name: "original-model" }),
      );
      await userEvent.click(
        screen.getByRole("button", { name: "Preview match" }),
      );
      expect(screen.getByText(/original-model matches/)).toBeVisible();

      view.rerenderWorkspace(workspace(editedSource("obsolete-model")));
      expect(
        screen.queryByText(/original-model matches/),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "original-model" }),
      ).not.toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "Preview match" }),
      ).toBeDisabled();
      expect(
        providersApi.getCodexMultiRouterModelCatalog,
      ).toHaveBeenCalledTimes(2);
      view.rerenderWorkspace(workspace(editedSource("fresh-model")));
      expect(
        providersApi.getCodexMultiRouterModelCatalog,
      ).toHaveBeenCalledTimes(3);
      await act(async () => fresh.resolve(catalogFor("fresh-model")));
      await act(async () => obsolete.resolve(catalogFor("obsolete-model")));

      expect(screen.getByRole("button", { name: "fresh-model" })).toBeVisible();
      expect(
        screen.queryByRole("button", { name: "obsolete-model" }),
      ).not.toBeInTheDocument();
    });

    it("withholds suggestions and manual matches when another enabled route has ambiguous ownership", async () => {
      const conflicting: Provider = {
        id: "preview-conflict",
        name: "Preview conflict",
        settingsConfig: {
          modelCatalog: {
            models: [
              { model: "conflicting-model" },
              { model: "CONFLICTING-MODEL", enabled: false },
            ],
          },
        },
      };
      const valid: Provider = {
        id: "preview-valid",
        name: "Preview valid",
        settingsConfig: { modelCatalog: { models: [{ model: "safe-model" }] } },
      };
      const draft = createDraftRoutingPlan([], []);
      const plan: Provider = {
        ...draft,
        settingsConfig: {
          ...draft.settingsConfig,
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            routes: [valid, conflicting].map((source) => ({
              id: source.id,
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "all" },
            })),
          },
        },
      };
      vi.mocked(providersApi.getCodexMultiRouterModelCatalog)
        .mockRejectedValueOnce(new Error("ambiguous_model_identity"))
        .mockResolvedValueOnce(savedRouterCatalog(plan.id));
      renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [conflicting, valid, plan],
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "test",
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
      expect(
        await screen.findByText("Could not load the saved routing plan."),
      ).toBeVisible();
      expect(
        screen.getByRole("button", { name: "Preview match" }),
      ).toBeDisabled();
      expect(
        screen.queryByRole("button", { name: "safe-model" }),
      ).not.toBeInTheDocument();
      await userEvent.click(
        screen.getByRole("button", { name: "Retry preview" }),
      );
      await waitFor(() =>
        expect(
          screen.getByRole("button", { name: "Preview match" }),
        ).toBeEnabled(),
      );
    });

    it.each(
      ["include", "all"].flatMap((mode) =>
        [false, true].map((reverse) => ({ mode, reverse })),
      ),
    )(
      "rejects a disabled public model despite a sibling wire collision ($mode, reverse=$reverse)",
      async ({ mode, reverse }) => {
        const models = [
          { model: "public", upstreamModel: "wire-public", enabled: false },
          { model: "sibling", upstreamModel: "public" },
        ];
        if (reverse) models.reverse();
        const source: Provider = {
          id: "preview-owner",
          name: "Preview owner",
          settingsConfig: { modelCatalog: { models } },
        };
        const draft = createDraftRoutingPlan([source], [source]);
        const plan: Provider = {
          ...draft,
          settingsConfig: {
            ...draft.settingsConfig,
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              routes: [
                {
                  id: "owned-preview",
                  enabled: true,
                  targetProviderId: source.id,
                  modelSelection:
                    mode === "include"
                      ? { mode: "include", models: ["public"] }
                      : { mode: "all" },
                  match: { models: ["public"], prefixes: [] },
                },
              ],
            },
          },
        };
        vi.mocked(
          providersApi.getCodexMultiRouterModelCatalog,
        ).mockResolvedValue(
          savedRouterCatalog(
            plan.id,
            mode === "all"
              ? [
                  {
                    visibleModel: "sibling",
                    routeId: "owned-preview",
                    targetProviderId: source.id,
                  },
                ]
              : [],
          ),
        );
        renderWorkspace(
          React.createElement(CodexRouterWorkspacePage, {
            providers: [source, plan],
            activeProviderId: plan.id,
            initialProviderId: plan.id,
            initialTab: "test",
            isProxyRunning: true,
            isCodexTakeoverActive: true,
            onEditProvider: vi.fn(),
            onDeletePlan: vi.fn(),
            onCreateProvider: vi.fn(),
          }),
        );
        await userEvent.type(
          screen.getByPlaceholderText(/gpt-5\.4-mini/),
          "public",
        );
        await userEvent.click(
          screen.getByRole("button", { name: "Preview match" }),
        );
        expect(
          screen.getByText(
            "public cannot be routed: it did not match any enabled model rule in the current plan.",
          ),
        ).toBeVisible();
      },
    );

    it("matches the projected alias and rejects the replaced source and wire IDs", async () => {
      const source: Provider = {
        id: "preview-alias-owner",
        name: "Preview alias owner",
        settingsConfig: {
          modelCatalog: {
            models: [{ model: "public", upstreamModel: "wire-public" }],
          },
        },
      };
      const draft = createDraftRoutingPlan([source], [source]);
      const plan: Provider = {
        ...draft,
        settingsConfig: {
          ...draft.settingsConfig,
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            routes: [
              {
                id: "owned-preview",
                enabled: true,
                targetProviderId: source.id,
                modelSelection: { mode: "include", models: ["public"] },
                aliases: { fast: "wire-public" },
              },
            ],
          },
        },
      };
      vi.mocked(providersApi.getCodexMultiRouterModelCatalog).mockResolvedValue(
        savedRouterCatalog(plan.id, [
          {
            visibleModel: "fast",
            routeId: "owned-preview",
            targetProviderId: source.id,
          },
        ]),
      );
      renderWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "test",
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );
      await userEvent.type(
        screen.getByPlaceholderText(/gpt-5\.4-mini/),
        "FAST",
      );
      await userEvent.click(
        screen.getByRole("button", { name: "Preview match" }),
      );
      expect(screen.getByText(/FAST matches/)).toBeVisible();
      const modelInput = screen.getByPlaceholderText(/gpt-5.4-mini/);
      for (const model of ["public", "wire-public"]) {
        await userEvent.clear(modelInput);
        await userEvent.type(modelInput, model);
        await userEvent.click(
          screen.getByRole("button", { name: "Preview match" }),
        );
        expect(
          screen.getByText(
            `${model} cannot be routed: it did not match any enabled model rule in the current plan.`,
          ),
        ).toBeVisible();
      }
    });
  });

  it("uses target provider catalogs when building routed sub-agent candidates", () => {
    const source: Provider = {
      id: "candidate-source",
      name: "Candidate Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "alpha" }, { model: "beta" }],
        },
      },
    };
    const router: Provider = {
      id: "candidate-router",
      name: "Candidate Router",
      category: "custom",
      settingsConfig: {},
    };
    const routes = [
      {
        provider: router,
        index: 0,
        route: {
          id: "candidate-route",
          enabled: true,
          targetProviderId: source.id,
          modelSelection: { mode: "include" as const, models: ["alpha"] },
          match: { models: ["alpha", "beta"], prefixes: [""] },
        },
      },
    ];

    expect(
      collectRoutedCatalogModels(
        routes,
        [{ model: "alpha" }, { model: "beta" }],
        new Map([
          [router.id, router],
          [source.id, source],
        ]),
      ),
    ).toEqual(["alpha"]);
  });

  it("excludes stale aliases and legacy matches from routed sub-agent candidates", () => {
    const source: Provider = {
      id: "candidate-source",
      name: "Candidate Source",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "alpha", upstreamModel: "wire-alpha" },
            { model: "hidden", enabled: false },
          ],
        },
      },
    };
    const router = createDraftRoutingPlan([], []);
    const providers = new Map([[source.id, source]]);
    const catalog = [
      { model: "alpha" },
      { model: "fast" },
      { model: "removed-alias" },
      { model: "hidden" },
      { model: "removed" },
    ];
    const includeRoute = {
      id: "include",
      targetProviderId: source.id,
      modelSelection: {
        mode: "include" as const,
        models: ["alpha", "removed", "hidden"],
      },
      aliases: { fast: "wire-alpha", "removed-alias": "removed" },
    };
    const legacyRoute = {
      id: "legacy",
      upstream: {
        providerId: source.id,
        modelMap: { fast: "wire-alpha", "removed-alias": "removed" },
      },
      match: {
        models: ["fast", "removed-alias", "hidden", "removed"],
        prefixes: ["removed"],
      },
    };

    expect(
      collectRoutedCatalogModels(
        [{ provider: router, index: 0, route: includeRoute }],
        catalog,
        providers,
      ),
    ).toEqual(["alpha", "fast"]);
    expect(
      collectRoutedCatalogModels(
        [{ provider: router, index: 0, route: legacyRoute }],
        catalog,
        providers,
      ),
    ).toEqual(["fast"]);
  });

  it("rejects a v2 follow-all projection with an ambiguous public ID and keeps unrelated closed selections", () => {
    const source: Provider = {
      id: "ambiguous-target",
      name: "Ambiguous Target",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "conflicting-model" },
            { model: "CONFLICTING-MODEL", enabled: false },
            { model: "unique-model" },
          ],
        },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const route = {
      id: "ambiguous-target-route",
      targetProviderId: source.id,
      modelSelection: { mode: "all" as const },
    };

    const providers = new Map([[source.id, source]]);
    const closed = {
      ...route,
      modelSelection: { mode: "include" as const, models: ["unique-model"] },
    };
    expect(buildModelCatalogForRoutes(plan, [route], providers).models).toEqual(
      [],
    );
    expect(
      buildModelCatalogForRoutes(plan, [closed], providers).models.map(
        (row) => row.model,
      ),
    ).toEqual(["unique-model"]);
  });

  it.each(["enabled", "excluded", "removed"])(
    "keeps the saved group as owner when a new public row claims its name (%s target)",
    (state) => {
      const group = "wire--codex-key-sublyx-first";
      const source: Provider = {
        id: "sublyx",
        name: "Sublyx",
        settingsConfig: {
          modelCatalog: {
            models: [
              { model: "Shared", upstreamModel: "other-wire" },
              ...(state === "removed"
                ? []
                : [
                    {
                      model: group,
                      upstreamModel: "wire",
                      apiKeyGroupId: "first",
                      enabled: state === "enabled",
                    },
                  ]),
            ],
          },
        },
      };
      const route = {
        id: "sublyx-route",
        targetProviderId: source.id,
        modelSelection: { mode: "all" as const },
        aliases: { shared: group },
      };
      const models = buildModelCatalogForRoutes(
        createDraftRoutingPlan([], []),
        [route],
        new Map([[source.id, source]]),
      ).models;
      expect(models.map((row) => [row.model, row.upstreamModel])).toEqual([
        ["Shared-sublyx", "other-wire"],
        ...(state === "enabled" ? [["shared", "wire"]] : []),
      ]);
    },
  );

  it("rejects a v2 projection with an ambiguous include or selected alias owner", () => {
    const source: Provider = {
      id: "shared-wire-source",
      name: "Shared wire source",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "first", upstreamModel: "shared-wire" },
            { model: "second", upstreamModel: "shared-wire" },
            { model: "unrelated" },
          ],
        },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const providers = new Map([[source.id, source]]);
    const route = {
      id: "shared-wire-route",
      targetProviderId: source.id,
      modelSelection: {
        mode: "include" as const,
        models: ["unrelated", "shared-wire"],
      },
    };
    expect(buildModelCatalogForRoutes(plan, [route], providers).models).toEqual(
      [],
    );
    const withAlias = {
      ...route,
      modelSelection: { mode: "all" as const },
      aliases: { fast: "shared-wire" },
    };
    expect(
      buildModelCatalogForRoutes(plan, [withAlias], providers).models,
    ).toEqual([]);
    expect(
      buildModelCatalogForRoutes(
        plan,
        [
          {
            ...withAlias,
            modelSelection: { mode: "include", models: ["first"] },
          },
        ],
        providers,
      ).models.map((row) => row.model),
    ).toEqual(["fast"]);
  });

  it("does not resurrect stale v2 match models when a target catalog is empty", () => {
    const source: Provider = {
      id: "empty-target",
      name: "Empty Target",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [] },
      },
    };
    const plan = createDraftRoutingPlan([], []);
    const route = {
      id: "empty-target-route",
      enabled: true,
      targetProviderId: source.id,
      modelSelection: { mode: "all" as const },
      match: { models: ["removed-model"], prefixes: ["removed-"] },
    };

    expect(
      buildModelCatalogForRoutes(plan, [route], new Map([[source.id, source]]))
        .models,
    ).toEqual([]);
    expect(
      collectRoutedCatalogModels(
        [{ provider: plan, index: 0, route }],
        [{ model: "removed-model" }],
        new Map([[source.id, source]]),
      ),
    ).toEqual([]);
  });

  it("does not resurrect stale v2 match models when the target catalog is missing", () => {
    const source: Provider = {
      id: "missing-target",
      name: "Missing Target",
      category: "custom",
      settingsConfig: {},
    };
    const plan: Provider = {
      ...createDraftRoutingPlan([], []),
      settingsConfig: {
        ...createDraftRoutingPlan([], []).settingsConfig,
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [],
        },
      },
    };
    const route = {
      id: "missing-target-route",
      enabled: true,
      targetProviderId: source.id,
      modelSelection: { mode: "all" as const },
      match: { models: ["removed-model"], prefixes: ["removed-"] },
    };

    expect(
      buildModelCatalogForRoutes(plan, [route], new Map([[source.id, source]]))
        .models,
    ).toEqual([]);
  });

  it("keeps OpenAI/Codex providers empty until their OAuth catalog is fetched", () => {
    const officialBackup: Provider = {
      id: "codex-official-backup",
      name: "OpenAI Official Backup",
      category: "official",
      settingsConfig: { auth: {}, config: "" },
    };

    const plan = createDraftRoutingPlan([officialBackup], [officialBackup]);

    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(plan.settingsConfig.codexRouting.spawnAgentModels ?? []).toEqual([]);
  });

  it("rebuilds an official route from the dynamically persisted OAuth catalog", () => {
    const officialBackup: Provider = {
      id: "codex-official-backup",
      name: "OpenAI Official Backup",
      category: "official",
      settingsConfig: {
        auth: {},
        config: "",
        modelCatalog: {
          models: [{ model: "gpt-5.6-sol", contextWindow: 372000 }],
        },
      },
    };
    const plan = createDraftRoutingPlan([officialBackup], [officialBackup]);
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: officialBackup.name,
          targetProviderId: officialBackup.id,
          match: { models: ["gpt-5.6-sol"], prefixes: ["gpt-"] },
        },
        0,
        new Set<string>(),
      ),
    ];

    const rebuilt = buildModelCatalogForRoutes(
      plan,
      routes,
      new Map([[officialBackup.id, officialBackup]]),
    );

    expect(rebuilt.models).toContainEqual({
      model: "gpt-5.6-sol",
      contextWindow: 372000,
      apiFormatSource: "provider",
      providerName: officialBackup.name,
      targetProviderId: officialBackup.id,
    });
  });

  it("excludes disabled routes from the injected model catalog", () => {
    const enabled: Provider = {
      id: "qwen-enabled",
      name: "Qwen Enabled",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const disabled: Provider = {
      id: "openai-disabled",
      name: "OpenAI Disabled",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    };
    const plan = createDraftRoutingPlan(
      [enabled, disabled],
      [enabled, disabled],
    );

    const rebuilt = buildModelCatalogForRoutes(
      plan,
      [
        {
          id: "qwen-route",
          enabled: true,
          targetProviderId: enabled.id,
          match: { models: ["qwen3.6"], prefixes: [] },
          upstream: { apiFormat: "openai_responses" },
        },
        {
          id: "openai-route",
          enabled: false,
          targetProviderId: disabled.id,
          match: { models: ["gpt-5.5"], prefixes: ["gpt-"] },
          upstream: { apiFormat: "openai_responses" },
        },
      ],
      new Map([
        [enabled.id, enabled],
        [disabled.id, disabled],
      ]),
    );

    expect(rebuilt.models.map((model) => model.model)).toEqual(["qwen3.6"]);
  });

  it("ignores a stale Router catalog and follows Provider order and routing policy", () => {
    const source: Provider = {
      id: "sorted-source",
      name: "Sorted Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "model-a", sortIndex: 0 },
            { model: "model-b", sortIndex: 1 },
          ],
        },
      },
    };
    const plan: Provider = {
      ...createDraftRoutingPlan([source], [source]),
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          spawnAgentModels: ["model-b"],
          routes: [],
        },
        modelCatalog: {
          models: [
            { model: "model-a", sortIndex: 1 },
            { model: "model-b", sortIndex: 0 },
          ],
          spawnAgentModels: ["model-a"],
        },
      },
    };

    const rebuilt = buildModelCatalogForRoutes(
      plan,
      [
        {
          id: "sorted-route",
          enabled: true,
          targetProviderId: source.id,
          match: { models: ["model-a", "model-b"], prefixes: [] },
          upstream: { apiFormat: "openai_responses" },
        },
      ],
      new Map([[source.id, source]]),
    );

    expect(rebuilt.models).toEqual([
      expect.objectContaining({
        model: "model-a",
        providerName: source.name,
        apiFormatSource: "provider",
      }),
      expect.objectContaining({
        model: "model-b",
        providerName: source.name,
        apiFormatSource: "provider",
      }),
    ]);
    expect(rebuilt.models.every((model) => model.sortIndex === undefined)).toBe(
      true,
    );
    expect(rebuilt.spawnAgentModels).toEqual(["model-b", "model-a"]);
  });

  it("repairs stale aliases while resetting router ordering without changing the source", async () => {
    const source: Provider = {
      id: "order-source",
      name: "Order Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "model-a", sortIndex: 0 },
            { model: "model-b", sortIndex: 1 },
          ],
        },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const unavailableUpstreamModel = "stale-model";
    const route = normalizeCodexRouteForSave(
      {
        label: source.name,
        enabled: true,
        targetProviderId: source.id,
        modelSelection: { mode: "all" },
        match: {
          models: ["model-a", "model-b"],
          prefixes: [],
        },
        aliases: { "model-b": unavailableUpstreamModel },
        upstream: { auth: { source: "provider_config" } },
      },
      0,
      new Set<string>(),
    );
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          ...plan.settingsConfig.codexRouting,
          modelOrder: ["model-b", "model-a"],
          routes: [serializeCodexRouteV2(route, 0)],
        },
      },
    };

    expect(
      projectCodexModelCatalog(
        routedPlan,
        new Map([[source.id, source]]),
      ).models.map((model) => model.model),
    ).toEqual(["model-b", "model-a"]);

    await renderSavedCatalogWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "model-order",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Restore default" }));

    await screen.findByText(/Restored newest-first model order/);
    expect(providersApi.updateCodexRouterIfUnchanged).toHaveBeenCalledTimes(1);
    const saved = vi.mocked(providersApi.updateCodexRouterIfUnchanged).mock
      .calls[0][0];
    expect(saved.id).toBe(routedPlan.id);
    expect(saved.settingsConfig.codexRouting.modelOrder).toEqual([
      "model-a",
      "model-b",
    ]);
    expect(saved.settingsConfig.codexRouting.routes).toEqual(
      routedPlan.settingsConfig.codexRouting.routes.map(
        (route: Record<string, unknown>) => ({ ...route, aliases: {} }),
      ),
    );
    expect(source.settingsConfig.modelCatalog.models[0].sortIndex).toBe(0);
  });

  it.each([
    ["modelCatalog", true],
    ["model_catalog", true],
    ["modelCatalog", false],
    ["model_catalog", false],
  ] as const)(
    "reconciles source references when hiding a model (%s, remaining=%s)",
    async (catalogKey, hasRemainingModel) => {
      const source: Provider = {
        id: "visibility-source",
        name: "Visibility Source",
        category: "custom",
        settingsConfig: {
          config: 'model = "model-a"\nmodel_reasoning_effort = "high"\n',
          [catalogKey]: {
            models: [
              { model: "model-a" },
              ...(hasRemainingModel ? [{ model: "model-b" }] : []),
            ],
            spawn_agent_models: ["model-a", "model-b"],
            displayNameStyle: "model-provider",
            customMetadata: { preserved: true },
          },
          codexApiKeyGroups: [
            {
              id: "shared",
              apiKeys: ["test-key"],
              models: ["model-a", "model-b"],
            },
          ],
        },
        meta: {
          codexProtocolOverrides: {
            "model-a": "openai_chat",
            "model-b": "openai_responses",
          },
        },
      };
      const plan = withEnabledProviderRoute(
        createDraftRoutingPlan([source], [source]),
        source,
      );
      const snapshot = JSON.stringify(source);
      vi.spyOn(window, "confirm").mockReturnValue(true);

      await renderSavedCatalogWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "model-order",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );

      await userEvent
        .setup()
        .click(screen.getByRole("button", { name: "Remove model-a" }));

      await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
      const [saved, appType] = vi.mocked(providersApi.update).mock.calls[0];
      expect(appType).toBe("codex");
      expect(saved.id).toBe(source.id);
      expect(saved.settingsConfig.modelCatalog).toMatchObject({
        models: [
          { model: "model-a", enabled: false },
          ...(hasRemainingModel ? [{ model: "model-b" }] : []),
        ],
        spawnAgentModels: hasRemainingModel ? ["model-b"] : [],
        displayNameStyle: "model-provider",
        customMetadata: { preserved: true },
      });
      expect(saved.settingsConfig.modelCatalog).not.toHaveProperty(
        "spawn_agent_models",
      );
      expect(saved.settingsConfig).not.toHaveProperty("model_catalog");
      expect(saved.settingsConfig.config).toBe(
        hasRemainingModel
          ? 'model = "model-b"\nmodel_reasoning_effort = "high"\n'
          : 'model_reasoning_effort = "high"\n',
      );
      expect(saved.settingsConfig.codexApiKeyGroups[0].models).toEqual(
        hasRemainingModel ? ["model-b"] : [],
      );
      expect(saved.meta?.codexProtocolOverrides).toEqual(
        hasRemainingModel ? { "model-b": "openai_responses" } : {},
      );
      expect(JSON.stringify(source)).toBe(snapshot);
      expect(screen.getByText(/Hidden model-a;/)).toBeInTheDocument();
    },
  );

  it("reconciles source-owned policies and preserves metadata during catalog refresh", () => {
    const source: Provider = {
      id: "refresh-policy-source",
      name: "Refresh Policy Source",
      settingsConfig: {
        config: 'model = "removed"\n',
        model_catalog: {
          models: [
            { model: "kept", upstream_model: "wire-kept" },
            { model: "removed" },
          ],
          spawn_agent_models: ["removed", "wire-kept"],
          displayNameStyle: "provider-model",
          customMetadata: { preserved: true },
        },
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "local",
              targetProviderId: "refresh-policy-source",
              modelSelection: {
                mode: "include",
                models: ["removed", "wire-kept"],
              },
              aliases: { fast: "wire-kept", stale: "removed" },
            },
            {
              id: "unloaded",
              targetProviderId: "unloaded-source",
              modelSelection: { mode: "include", models: ["external-model"] },
            },
          ],
          modelOrder: ["removed", "wire-kept"],
          spawnAgentModels: ["removed", "wire-kept"],
          subagentV2: {
            profiles: {
              removed: { model: "removed" },
              kept: { model: "wire-kept" },
            },
          },
        },
      },
    };
    const snapshot = JSON.stringify(source);
    const saved = providerWithFetchedModelCatalog(source, [
      { id: "wire-kept", ownedBy: null },
    ]);

    expect(saved.settingsConfig.modelCatalog).toMatchObject({
      spawnAgentModels: ["kept"],
      displayNameStyle: "provider-model",
      customMetadata: { preserved: true },
    });
    expect(saved.settingsConfig).not.toHaveProperty("model_catalog");
    expect(saved.settingsConfig.codexRouting).toMatchObject({
      routes: [
        {
          id: "local",
          modelSelection: { mode: "include", models: ["kept"] },
          aliases: { fast: "kept" },
        },
        source.settingsConfig.codexRouting.routes[1],
      ],
      modelOrder: ["kept"],
      spawnAgentModels: ["kept"],
      subagentV2: { profiles: { kept: { model: "kept" } } },
    });
    expect(saved.settingsConfig.config).toBe('model = "kept"\n');
    expect(JSON.stringify(source)).toBe(snapshot);
  });

  it("hides an included picker model through its upstream route alias", async () => {
    const source: Provider = {
      id: "hide-alias-source",
      name: "Hide Alias Source",
      settingsConfig: {
        config: 'model = "picker-model"\n',
        modelCatalog: {
          models: [
            { model: "picker-model", upstreamModel: "wire-model" },
            { model: "not-selected" },
          ],
        },
      },
    };
    const plan: Provider = {
      ...createDraftRoutingPlan([source], [source]),
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "alias-route",
              targetProviderId: source.id,
              modelSelection: { mode: "include", models: ["picker-model"] },
              aliases: { fast: "WIRE-MODEL" },
            },
          ],
        },
      },
    };
    vi.spyOn(window, "confirm").mockReturnValue(true);
    await renderSavedCatalogWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "model-order",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Remove fast" }));
    await waitFor(() => expect(providersApi.update).toHaveBeenCalledOnce());
    const saved = vi.mocked(providersApi.update).mock.calls[0][0];
    expect(saved.id).toBe(source.id);
    expect(saved.settingsConfig.modelCatalog.models).toEqual([
      { model: "picker-model", upstreamModel: "wire-model", enabled: false },
      { model: "not-selected" },
    ]);
    expect(saved.settingsConfig.config).toBe('model = "not-selected"\n');
  });

  it("does not resurrect a hidden model when refreshing the upstream catalog", () => {
    const source: Provider = {
      id: "refresh-hidden-source",
      name: "Refresh Hidden Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "hidden-model", enabled: false, sortIndex: 3 }],
        },
      },
    };

    const refreshed = providerWithFetchedModelCatalog(source, [
      { id: "hidden-model", ownedBy: null, supportsImage: true },
    ]);

    expect(refreshed.settingsConfig?.modelCatalog?.models).toContainEqual(
      expect.objectContaining({
        model: "hidden-model",
        enabled: false,
        sortIndex: 3,
        supportsImage: true,
      }),
    );
  });

  it.each([
    {
      label: "absent",
      configured: {},
      expected: undefined,
      effective: ["unselected-model", "preferred-model"],
    },
    {
      label: "explicitly empty",
      configured: { spawnAgentModels: [] },
      expected: [],
      effective: ["unselected-model", "preferred-model"],
    },
    {
      label: "configured with a legacy alias and a removed model",
      configured: { spawn_agent_models: ["OLD-PREFERRED", "removed-model"] },
      expected: ["preferred-model"],
      effective: ["preferred-model", "unselected-model"],
    },
  ])(
    "preserves $label preferences separately from effective Sub-Agent defaults on catalog refresh",
    ({ configured, expected, effective }) => {
      const source: Provider = {
        id: "refresh-preferred-source",
        name: "Refresh Preferred Source",
        settingsConfig: {
          modelCatalog: {
            models: [
              { model: "unselected-model" },
              { model: "preferred-model", aliases: ["old-preferred"] },
              { model: "removed-model" },
            ],
            ...configured,
          },
        },
      };

      const refreshed = providerWithFetchedModelCatalog(source, [
        { id: "unselected-model", ownedBy: null },
        { id: "preferred-model", ownedBy: null },
      ]);

      const catalog = refreshed.settingsConfig.modelCatalog;
      expect(catalog.spawnAgentModels).toEqual(expected);
      expect(catalog).not.toHaveProperty("spawn_agent_models");
      if (expected === undefined) {
        expect(catalog).not.toHaveProperty("spawnAgentModels");
      }
      expect(readIncludedCodexModelCatalog(refreshed).spawnAgentModels).toEqual(
        effective,
      );
    },
  );

  it("disables a previously enabled model omitted by the refreshed upstream catalog", () => {
    const source: Provider = {
      id: "refresh-removed-source",
      name: "Refresh Removed Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "kept-model" }, { model: "removed-model" }],
          spawnAgentModels: ["removed-model", "kept-model"],
        },
      },
    };

    const refreshed = providerWithFetchedModelCatalog(source, [
      { id: "kept-model", ownedBy: null },
    ]);

    expect(refreshed.settingsConfig?.modelCatalog?.models).toEqual([
      expect.objectContaining({ model: "kept-model" }),
      expect.objectContaining({ model: "removed-model", enabled: false }),
    ]);
    expect(refreshed.settingsConfig?.modelCatalog?.spawnAgentModels).toEqual([
      "kept-model",
    ]);
  });

  it("keeps independent key-group inventory during a single-key catalog refresh", () => {
    const source: Provider = {
      id: "grouped-source",
      name: "Grouped Source",
      settingsConfig: {
        codexApiKeyGroups: [
          { id: "other", apiKeys: ["other-key"], models: ["other-model"] },
        ],
        modelCatalog: {
          models: [{ model: "primary-model" }, { model: "other-model" }],
        },
      },
    };

    const refreshed = providerWithFetchedModelCatalog(source, [
      { id: "primary-model", ownedBy: null },
    ]);
    expect(refreshed.settingsConfig.modelCatalog.models).toEqual([
      { model: "primary-model" },
      { model: "other-model" },
    ]);
  });

  it("keeps newly discovered official models excluded when a curated inventory already exists", () => {
    const source: Provider = {
      id: "curated-official-refresh",
      name: "Curated Official",
      category: "official",
      settingsConfig: {
        auth: {},
        config: "",
        modelCatalog: {
          models: [
            { model: "kept-model" },
            { model: "hidden-model", enabled: false },
          ],
          spawnAgentModels: ["hidden-model", "kept-model"],
        },
      },
    };
    const refreshed = providerWithFetchedModelCatalog(source, [
      { id: "kept-model", ownedBy: null },
      { id: "hidden-model", ownedBy: null },
      { id: "new-model", ownedBy: null },
    ]);
    expect(refreshed.settingsConfig.modelCatalog.models).toEqual([
      expect.objectContaining({ model: "kept-model" }),
      expect.objectContaining({ model: "hidden-model", enabled: false }),
      expect.objectContaining({ model: "new-model", enabled: false }),
    ]);
    expect(refreshed.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
      "kept-model",
    ]);
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([refreshed], [refreshed]),
      refreshed,
    );
    expect(
      projectCodexModelCatalog(
        plan,
        new Map([[refreshed.id, refreshed]]),
      ).models.map((model) => model.model),
    ).toEqual(["kept-model"]);
  });

  it("refreshes an aliased catalog row by its upstream identity", () => {
    const source: Provider = {
      id: "aliased-refresh-source",
      name: "Aliased Refresh Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "gpt-6.1-sol-sublyx",
              upstreamModel: "gpt-6.1-sol",
              canonicalSlug: "gpt-6.1-sol",
            },
          ],
        },
      },
    };

    const refreshed = providerWithFetchedModelCatalog(source, [
      {
        id: "GPT-6.1-SOL",
        ownedBy: "OpenAI",
        contextWindow: 256000,
      },
    ]);

    expect(refreshed.settingsConfig?.modelCatalog?.models).toEqual([
      expect.objectContaining({
        model: "gpt-6.1-sol-sublyx",
        upstreamModel: "gpt-6.1-sol",
        contextWindow: 256000,
      }),
    ]);
  });

  it("applies official reasoning metadata when refreshing an OAuth model", () => {
    const source: Provider = {
      id: "official-source",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-6-astra" }] },
      },
    };
    const reasoning = {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: ["low", "medium", "high", "xhigh", "max"],
      defaultEffort: "low",
      disableAllowed: false,
      upstream: {
        format: "string",
        parameter: "reasoning_effort",
        effortMap: { none: "low", minimal: "low" },
      },
      source: "official",
      confidence: "authoritative",
    };

    const refreshed = providerWithFetchedModelCatalog(source, [
      {
        id: "gpt-6-astra",
        ownedBy: "Codex",
        reasoning,
      } as unknown as FetchedModel,
    ]);

    expect(
      refreshed.settingsConfig?.modelCatalog?.models?.[0]?.reasoning,
    ).toEqual(reasoning);
  });

  it.each(["modelCatalog", "model_catalog"])(
    "restores the only hidden model without losing %s metadata",
    async (catalogKey) => {
      const source: Provider = {
        id: "hidden-only-source",
        name: "Hidden Only Source",
        category: "custom",
        settingsConfig: {
          config: 'model = "wire-hidden"\n',
          [catalogKey]: {
            models: [
              {
                model: "hidden-model",
                upstream_model: "wire-hidden",
                enabled: false,
              },
            ],
            spawn_agent_models: ["wire-hidden"],
            displayNameStyle: "provider-model",
            customMetadata: { preserved: true },
          },
        },
      };
      const plan = withEnabledProviderRoute(
        createDraftRoutingPlan([source], [source]),
        source,
      );

      await renderSavedCatalogWorkspace(
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "model-order",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      );

      expect(
        await screen.findByText(/Hidden models \(1\)/),
      ).toBeInTheDocument();
      await userEvent
        .setup()
        .click(screen.getByRole("button", { name: "Restore" }));

      await waitFor(() => {
        const updated = vi.mocked(providersApi.update).mock.calls.at(-1)?.[0];
        expect(updated?.id).toBe(source.id);
        expect(updated?.settingsConfig?.modelCatalog?.models).toEqual([
          { model: "hidden-model", upstream_model: "wire-hidden" },
        ]);
        expect(updated?.settingsConfig?.modelCatalog).toMatchObject({
          spawnAgentModels: ["hidden-model"],
          displayNameStyle: "provider-model",
          customMetadata: { preserved: true },
        });
        expect(updated?.settingsConfig).not.toHaveProperty("model_catalog");
        expect(updated?.settingsConfig?.config).toBe(
          'model = "hidden-model"\n',
        );
      });
    },
  );

  it("keeps unsaved route picker enabled draft state across candidate refreshes", () => {
    const currentEnabledIds = new Set(["openai-route"]);

    expect(
      Array.from(
        mergeRoutePickerDraftIds(
          currentEnabledIds,
          ["openai-route", "qwen-route"],
          ["openai-route", "qwen-route"],
          ["qwen-route"],
        ),
      ),
    ).toEqual(["openai-route"]);
  });

  it("applies route picker defaults only to newly discovered candidates", () => {
    const currentEnabledIds = new Set(["openai-route"]);

    expect(
      Array.from(
        mergeRoutePickerDraftIds(
          currentEnabledIds,
          ["openai-route", "qwen-route"],
          ["openai-route", "qwen-route", "deepseek-route"],
          ["qwen-route", "deepseek-route"],
        ),
      ),
    ).toEqual(["openai-route", "deepseek-route"]);
  });

  it("updates multirouter settings without dropping routes or model catalog", () => {
    const qwen: Provider = {
      id: "codex-qwen",
      name: "Qwen Local",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3.6" }] },
      },
    };
    const plan = createDraftRoutingPlan([qwen], [qwen]);
    const savedPlan: Provider = {
      ...plan,
      name: "Old MultiRouter",
      notes: "old notes",
      settingsConfig: {
        ...plan.settingsConfig,
        modelCatalog: {
          models: [{ model: "qwen3.6" }],
          spawnAgentModels: ["qwen3.6"],
        },
        codexRouting: {
          enabled: true,
          defaultRouteId: "codex-qwen",
          routes: [
            {
              id: "codex-qwen",
              label: "Qwen Local",
              enabled: true,
              targetProviderId: qwen.id,
              match: { models: ["qwen3.6"] },
            },
          ],
        },
      },
    };

    const updated = applyMultiRouterSettingsDraft(savedPlan, {
      name: "Daily MultiRouter",
      notes: "primary plan",
      enabled: false,
      hostedTools: {
        webSearch: false,
        imageGeneration: true,
      },
    });

    expect(updated.name).toBe("Daily MultiRouter");
    expect(updated.notes).toBe("primary plan");
    expect(updated.settingsConfig.base_url).toBe("http://127.0.0.1:15721/v1");
    expect(updated.settingsConfig.baseUrl).toBe("http://127.0.0.1:15721/v1");
    expect(updated.settingsConfig.modelCatalog).toEqual(
      savedPlan.settingsConfig.modelCatalog,
    );
    expect(readCodexRouting(updated)?.enabled).toBe(false);
    expect(readCodexRouting(updated)?.routes).toEqual(
      readCodexRouting(savedPlan)?.routes,
    );
    expect(readCodexRouting(updated)?.defaultRouteId).toBeUndefined();
    expect(updated.settingsConfig.hostedTools).toEqual({
      webSearch: { enabled: false },
      imageGeneration: { enabled: true },
    });
  });

  it("removes a stale derived catalog when saving schema v2 Router settings", () => {
    const plan: Provider = {
      id: "router-v2",
      name: "Router V2",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [],
        },
        modelCatalog: {
          models: [{ model: "stale-model" }],
          spawnAgentModels: ["stale-model"],
        },
      },
    };

    const updated = applyMultiRouterSettingsDraft(plan, {
      name: plan.name,
      enabled: true,
      hostedTools: {
        webSearch: false,
        imageGeneration: false,
      },
    });

    expect(updated.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(updated.settingsConfig).not.toHaveProperty("model_catalog");
  });

  it("normalizes listener config into a usable Codex proxy base url", () => {
    expect(buildCodexProxyBaseUrl("0.0.0.0", 15721)).toBe(
      "http://127.0.0.1:15721/v1",
    );
    expect(buildCodexProxyBaseUrl("::", 15721)).toBe("http://[::1]:15721/v1");

    expect(validateProxyListenDraft("127.0.0.1", "15721")).toEqual({
      ok: true,
      listenAddress: "127.0.0.1",
      listenPort: 15721,
      baseUrl: "http://127.0.0.1:15721/v1",
    });
    expect(validateProxyListenDraft("127.0.0.1", "abc")).toEqual({
      ok: false,
      error: "The listen port must be a number from 1024 to 65535.",
    });
  });

  it("preserves legacy authentication fields when saving unrelated Router settings", () => {
    const plan: Provider = {
      id: "legacy-router",
      name: "Legacy Router",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          routes: [
            {
              id: "official",
              targetProviderId: "codex-official",
              match: { models: ["gpt-5.6"] },
              upstream: {
                apiFormat: "openai_responses",
                auth: {
                  source: "managed_codex_oauth",
                  authProvider: "codex_oauth",
                  accountId: "acct-old",
                },
              },
            },
            {
              id: "qwen",
              targetProviderId: "qwen",
              match: { models: ["qwen3.6"] },
              upstream: {
                apiFormat: "openai_chat",
                auth: { source: "provider_config" },
              },
            },
          ],
        },
      },
    };

    const updated = applyMultiRouterSettingsDraft(plan, {
      name: plan.name,
      enabled: true,
      hostedTools: {
        webSearch: true,
        imageGeneration: false,
      },
    });
    const routing = readCodexRouting(updated)!;

    expect(routing.officialAuth).toBeUndefined();
    expect(routing.routes?.[0].upstream?.auth).toEqual({
      source: "managed_codex_oauth",
      authProvider: "codex_oauth",
      accountId: "acct-old",
    });
    expect(routing.routes?.[1].upstream?.auth).toEqual({
      source: "provider_config",
    });
  });

  it("reports multirouter runtime state from current provider and takeover status", () => {
    const plan = createDraftRoutingPlan([], []);

    expect(
      buildMultiRouterRuntimeStatus({
        selectedPlan: plan,
        selectedRouting: readCodexRouting(plan),
        enabledRouteCount: 1,
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: "other-router",
      }).label,
    ).toBe("Not published");

    expect(
      buildMultiRouterRuntimeStatus({
        selectedPlan: plan,
        selectedRouting: readCodexRouting(plan),
        enabledRouteCount: 1,
        isProxyRunning: false,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
      }).label,
    ).toBe("Proxy not running");

    expect(
      buildMultiRouterRuntimeStatus({
        selectedPlan: plan,
        selectedRouting: readCodexRouting(plan),
        enabledRouteCount: 0,
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
      }).label,
    ).toBe("No enabled rules");

    expect(
      buildMultiRouterRuntimeStatus({
        selectedPlan: plan,
        selectedRouting: readCodexRouting(plan),
        enabledRouteCount: 1,
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
      }),
    ).toMatchObject({
      running: true,
      label: "Running",
      tone: "ok",
    });
  });

  it("links from Codex Status to the main Cockpit Dashboard", async () => {
    const source: Provider = {
      id: "status-observability-source",
      name: "Status observability source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "status-model" }] },
      },
    };
    const plan = withEnabledProviderRoute(
      createDraftRoutingPlan([source], [source]),
      source,
    );
    const onOpenCockpitDashboard = vi.fn();

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onOpenCockpitDashboard,
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    expect(screen.queryByTestId("stream-retry-activity-panel")).toBeNull();
    expect(
      screen.queryByTestId("stream-retry-header-toggle"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("Total proxy requests")).not.toBeInTheDocument();
    expect(screen.queryByText("Latest error")).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", {
        name: /cockpit dashboard|cockpitDashboard\.title/i,
      }),
    );

    expect(onOpenCockpitDashboard).toHaveBeenCalledOnce();
    expect(proxyApi.getRequestHealthDiagnostics).not.toHaveBeenCalled();
    expect(screen.queryByTestId("stream-retry-activity-panel")).toBeNull();
  });

  // 当本地代理、Codex 接管、当前方案路由和最新真实转发都成功时，
  // Status页应在原地给出完成结果，不再触发 App 进入历史修复。
  it("shows runtime validation success in the workspace without a post-setup callback", async () => {
    const source: Provider = {
      id: "codex-online-source",
      name: "Online Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "test-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: source.name,
          targetProviderId: source.id,
          match: { models: ["test-model"] },
        },
        0,
        new Set<string>(),
      ),
    ];
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };
    requestLogsFixture.value = {
      data: {
        data: [
          createCodexProxyLog({
            providerId: "codex-online-source",
            model: "test-model",
            requestModel: "test-model",
          }),
        ],
        total: 1,
        page: 0,
        pageSize: 500,
      },
      isLoading: false,
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(
        screen.getByText("MultiRouter verified with a real request"),
      ).toBeInTheDocument(),
    );
  });

  it("only polls the live projection while viewing Link status", async () => {
    vi.useFakeTimers();
    const source: Provider = {
      id: "projection-poll-source",
      name: "Projection source",
      category: "custom",
      settingsConfig: { modelCatalog: { models: [{ model: "poll-model" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const advance = (time: number) =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(time);
      });
    const inspect = providersApi.inspectCodexMultiRouterProjection;
    await advance(1);
    expect(inspect).toHaveBeenCalledOnce();
    expect(inspect).toHaveBeenCalledWith(plan.id);

    fireEvent.click(screen.getByRole("button", { name: /^Traffic/ }));
    await advance(30_000);
    expect(inspect).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: /^Link Listener/ }));
    await advance(1);
    expect(inspect).toHaveBeenCalledTimes(2);
    await advance(15_000);
    expect(inspect).toHaveBeenCalledTimes(3);
  });

  it("does not offer a second resync action while the projection check is loading", async () => {
    const source: Provider = {
      id: "projection-loading-source",
      name: "Projection loading source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "loading-model" }] },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    vi.mocked(
      providersApi.inspectCodexMultiRouterProjection,
    ).mockImplementationOnce(
      () => new Promise<CodexRoutingProjectionStatus>(() => {}),
    );

    await renderOfficialCatalogStatus(source, plan);

    expect(
      await screen.findByText("MultiRouter catalog projection: Checking…"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "Force refresh official model catalog",
      }),
    ).toBeEnabled();
    expect(
      screen.queryByRole("button", { name: "Resync catalog" }),
    ).not.toBeInTheDocument();
  });

  it("checks the local projection while offline before showing synchronization", async () => {
    const source: Provider = {
      id: "offline-live-catalog-source",
      name: "Offline live catalog source",
      settingsConfig: { modelCatalog: { models: [{ model: "worker" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const inspection = createDeferred<CodexRoutingProjectionStatus>();
    const inspectProjection = vi.mocked(
      providersApi.inspectCodexMultiRouterProjection,
    );
    inspectProjection.mockReturnValueOnce(inspection.promise);

    const wasOnline = onlineManager.isOnline();
    let unmount: (() => void) | undefined;
    onlineManager.setOnline(false);
    try {
      ({ unmount } = await renderOfficialCatalogStatus(source, plan));

      expect(inspectProjection).toHaveBeenCalledOnce();
      expect(inspectProjection).toHaveBeenCalledWith(plan.id);
      expect(
        screen.getByText("MultiRouter catalog projection: Checking…"),
      ).toBeInTheDocument();
      expect(
        screen.queryByText("MultiRouter catalog projection: Synchronized"),
      ).not.toBeInTheDocument();

      inspection.resolve({
        schemaVersion: 1,
        routerProviderId: plan.id,
        state: "ready",
        dependencyFingerprint: "offline-fingerprint",
        generatedAt: "2026-09-23T03:00:00Z",
        warnings: [],
        routes: [],
      });
      expect(
        await screen.findByText("MultiRouter catalog projection: Synchronized"),
      ).toBeInTheDocument();
    } finally {
      unmount?.();
      onlineManager.setOnline(wasOnline);
    }
  });

  it("shows a failed inspection even when the previous projection was inactive", async () => {
    const source: Provider = {
      id: "offline-projection-source",
      name: "Offline projection source",
      settingsConfig: { modelCatalog: { models: [{ model: "worker" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const inspection = createDeferred<CodexRoutingProjectionStatus>();
    vi.mocked(providersApi.inspectCodexMultiRouterProjection)
      .mockResolvedValueOnce({
        schemaVersion: 1,
        routerProviderId: plan.id,
        state: "not_required",
        dependencyFingerprint: "inactive",
        generatedAt: "2026-08-21T00:00:00Z",
        warnings: [],
        routes: [],
      })
      .mockReturnValueOnce(inspection.promise);
    const { queryClient } = await renderOfficialCatalogStatus(source, plan);
    await screen.findByText(
      "MultiRouter catalog projection: Generated on activation",
    );

    const queryKey = codexMultiRouterProjectionQueryKey(plan.id);
    void queryClient.invalidateQueries({ queryKey });
    await screen.findByText("MultiRouter catalog projection: Checking…");

    await act(async () => {
      inspection.reject(new Error("Unable to inspect the live catalog"));
    });
    expect(
      await screen.findByText("MultiRouter catalog projection: Pending sync"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/Unable to inspect the live catalog/),
    ).toBeInTheDocument();
  });

  it("repairs catalog drift in one click even when the official snapshot is unavailable", async () => {
    const source: Provider = {
      id: "5626e6b9-33cb-4c3b-8d16-af8176e16209",
      name: "DeepSeek Relay",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "deepseek-v4-flash",
              upstreamModel: "deepseek-v4-flash-0731",
            },
          ],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const staleStatus: CodexRoutingProjectionStatus = {
      schemaVersion: 1,
      routerProviderId: plan.id,
      state: "pending",
      dependencyFingerprint: "stale-fingerprint",
      generatedAt: "2026-08-21T00:00:00Z",
      warnings: [],
      routes: [
        {
          routeId: `router-${source.id}`,
          routeLabel: `router-${source.id}`,
          targetProviderId: source.id,
          targetProviderName: source.name,
          visibleModel: "deepseek-v4-flash",
          canonicalModel: "deepseek-v4-flash",
          upstreamModel: "deepseek-v4-flash-0731",
          apiFormat: "openai_responses",
          apiFormatSource: "provider",
          authOwner: "provider_config",
          capabilitySources: {
            contextWindow: "provider_model",
            inputModalities: "provider_model",
            reasoning: "provider_model",
            codexCache: "provider_model",
          },
        },
      ],
      lastErrorCode: "projection_live_drift",
      lastError:
        "Codex live catalog, config, cache, or managed Agent files differ from the current Provider-derived projection",
    };
    vi.mocked(
      providersApi.inspectCodexMultiRouterProjection,
    ).mockResolvedValueOnce(staleStatus);
    const synchronizedStatus: CodexRoutingProjectionStatus = {
      ...staleStatus,
      state: "ready",
      dependencyFingerprint: "synchronized-fingerprint",
      lastErrorCode: null,
      lastError: null,
    };
    vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
      source: "unavailable",
      fetchedAt: null,
      modelCount: 0,
      usedStaleCache: false,
      projectionApplied: true,
      projectionReason: null,
      projectionError: null,
      projectionStatus: synchronizedStatus,
      refreshError: "Unable to refresh the official model catalog",
    });
    const { queryClient } = await renderOfficialCatalogStatus(source, plan);

    await waitFor(() =>
      expect(
        screen.getByText("MultiRouter catalog projection: Pending sync"),
      ).toBeInTheDocument(),
    );
    queryClient.setQueryData(
      orchestrationProjectionQuery.queryKey,
      staleStatus,
    );
    expect(plan.settingsConfig.codexRouting.schemaVersion).toBe(2);
    expect(plan.meta?.apiFormat).toBeUndefined();
    expect(
      await screen.findByText(/projection_live_drift/),
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByText("Current active mappings")).toBeInTheDocument(),
    );
    expect(
      screen.getByText(/DeepSeek Relay \/ DeepSeek Relay/),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/deepseek-v4-flash → deepseek-v4-flash-0731/),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(`router-${source.id}`, { exact: true }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(
        /Use Force refresh official model catalog above to sync the live catalog/,
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/to retry the live catalog update/),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Resync catalog" }),
    ).not.toBeInTheDocument();

    await userEvent.setup().click(
      screen.getByRole("button", {
        name: "Force refresh official model catalog",
      }),
    );
    expect(
      await screen.findByText("Official snapshot refresh failed"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", {
        name: /^(Resync catalog|Sync model catalog(?:ue)?)$/i,
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByText(/Upstream refresh failed/)).toBeInTheDocument();
    expect(
      screen.getByText("MultiRouter catalog projection: Synchronized"),
    ).toBeInTheDocument();
    expect(
      queryClient.getQueryData(["codexMultiRouterProjection", plan.id]),
    ).toEqual(synchronizedStatus);
    expect(
      queryClient.getQueryData(orchestrationProjectionQuery.queryKey),
    ).toEqual(synchronizedStatus);
    expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledOnce();
    expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledWith(plan.id);
    expect(
      providersApi.inspectCodexMultiRouterProjection,
    ).toHaveBeenCalledOnce();
    expect(providersApi.retryCodexMultiRouterProjection).not.toHaveBeenCalled();
  });

  it.each(["active", "router"])(
    "keeps a newer %s projection when the official refresh reply arrives late",
    async (updatedView) => {
      const source: Provider = {
        id: "concurrent-official-source",
        name: "Concurrent official catalog source",
        settingsConfig: { modelCatalog: { models: [{ model: "test-model" }] } },
      };
      const plan = createDraftRoutingPlan([source], [source]);
      const previous: CodexRoutingProjectionStatus = {
        schemaVersion: 1,
        routerProviderId: plan.id,
        state: "ready",
        dependencyFingerprint: "previous-projection",
        generatedAt: "2026-08-21T00:00:00Z",
        warnings: [],
        routes: [],
      };
      const newer: CodexRoutingProjectionStatus = {
        ...previous,
        state: "pending",
        dependencyFingerprint: "newer-provider-save",
        lastErrorCode: "projection_publish_failed",
        lastError: "Publishing the newer provider settings failed",
      };
      const refresh = createDeferred<CodexOfficialCatalogRefreshResult>();
      vi.mocked(refreshCodexOfficialModelCatalog).mockReturnValueOnce(
        refresh.promise,
      );
      const inspectProjection = vi.mocked(
        providersApi.inspectCodexMultiRouterProjection,
      );
      inspectProjection
        .mockResolvedValueOnce(previous)
        .mockResolvedValueOnce(newer);
      const { queryClient } = await renderOfficialCatalogStatus(source, plan);
      await screen.findByText("MultiRouter catalog projection: Synchronized");
      const activeKey = orchestrationProjectionQuery.queryKey;
      const queryKey = codexMultiRouterProjectionQueryKey(plan.id);
      queryClient.setQueryData(activeKey, previous);

      const action = { name: "Force refresh official model catalog" };
      const user = userEvent.setup();
      await user.click(screen.getByRole("button", action));
      const refreshing = screen.getByRole("button", {
        name: "Refreshing official catalog",
      });
      expect(refreshing).toBeDisabled();
      await user.click(refreshing);
      expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledOnce();
      const changedKey = updatedView === "active" ? activeKey : queryKey;
      await act(async () => {
        queryClient.setQueryData(changedKey, newer);
        refresh.resolve({
          source: "openai_codex_models_json",
          fetchedAt: "2026-08-21T00:01:00Z",
          modelCount: 1,
          usedStaleCache: false,
          projectionApplied: true,
          projectionReason: null,
          projectionError: null,
          projectionStatus: { ...previous, dependencyFingerprint: "refresh" },
          refreshError: null,
        });
      });

      await waitFor(() =>
        expect(screen.getByRole("button", action)).toBeEnabled(),
      );
      expect(queryClient.getQueryData(queryKey)).toEqual(newer);
      expect(queryClient.getQueryData(activeKey)).toEqual(
        updatedView === "active" ? newer : previous,
      );
      expect(queryClient.getQueryState(activeKey)?.isInvalidated).toBe(true);
      expect(inspectProjection).toHaveBeenCalledTimes(2);
      expect(
        screen.getByText("MultiRouter catalog projection: Pending sync"),
      ).toBeInTheDocument();
      expect(
        screen.getByText(/Publishing the newer provider settings failed/),
      ).toBeInTheDocument();
      expect(
        screen.getByText("Official snapshot refreshed"),
      ).toBeInTheDocument();
      expect(
        screen.queryByText("Active MultiRouter catalog refreshed"),
      ).not.toBeInTheDocument();
    },
  );

  it("uses the same catalog action to retry a failed publish when the proxy is off", async () => {
    const source: Provider = {
      id: "projection-publish-error-source",
      name: "Projection publish error source",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: "publish-error-model" }] },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const failedStatus: CodexRoutingProjectionStatus = {
      schemaVersion: 1,
      routerProviderId: plan.id,
      state: "pending",
      dependencyFingerprint: "failed-fingerprint",
      generatedAt: "2026-08-21T00:00:00Z",
      warnings: [],
      routes: [],
      lastErrorCode: "projection_publish_failed",
      lastError:
        "Codex MultiRouter projection publish failed; retry is available",
    };
    const readyStatus: CodexRoutingProjectionStatus = {
      ...failedStatus,
      state: "ready",
      lastErrorCode: null,
      lastError: null,
    };
    const result = {
      source: "openai_codex_models_json",
      fetchedAt: "2026-09-23T03:00:00Z",
      modelCount: 11,
      usedStaleCache: false,
      refreshError: null,
    };
    vi.mocked(refreshCodexOfficialModelCatalog)
      .mockResolvedValueOnce({
        ...result,
        projectionApplied: false,
        projectionReason: "projection_publish_failed",
        projectionError: failedStatus.lastError!,
        projectionStatus: failedStatus,
      })
      .mockResolvedValueOnce({
        ...result,
        projectionApplied: true,
        projectionReason: null,
        projectionError: null,
        projectionStatus: readyStatus,
      });

    await renderOfficialCatalogStatus(source, plan, false);

    const user = userEvent.setup();
    const catalogAction = { name: "Force refresh official model catalog" };
    await user.click(screen.getByRole("button", catalogAction));
    expect(
      await screen.findByText("MultiRouter catalog projection: Pending sync"),
    ).toBeInTheDocument();
    expect(screen.getByText(/projection_publish_failed/)).toBeInTheDocument();
    expect(
      screen.getByText(
        "Use Force refresh official model catalog above to retry the live catalog update.",
      ),
    ).toBeInTheDocument();
    expect(screen.getByText("Official snapshot refreshed")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Resync catalog" }),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", catalogAction));
    expect(
      await screen.findByText("MultiRouter catalog projection: Synchronized"),
    ).toBeInTheDocument();
    expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledTimes(2);
    expect(refreshCodexOfficialModelCatalog).toHaveBeenNthCalledWith(
      2,
      plan.id,
    );
    expect(providersApi.retryCodexMultiRouterProjection).not.toHaveBeenCalled();
    expect(
      providersApi.inspectCodexMultiRouterProjection,
    ).toHaveBeenCalledTimes(1);
  });

  it.each([
    [
      "catalog_not_cc_switch_owned",
      "The live Codex catalog is outside CCSwitchMulti management",
    ],
    [
      "provider_not_cc_switch_router",
      "The live Codex configuration is using a different model provider",
    ],
  ])(
    "shows the %s ownership error without prompting another sync",
    async (reason, error) => {
      const source: Provider = {
        id: "foreign-catalog-source",
        name: "Foreign catalog source",
        settingsConfig: { modelCatalog: { models: [{ model: "test-model" }] } },
      };
      const plan = createDraftRoutingPlan([source], [source]);
      vi.mocked(
        providersApi.inspectCodexMultiRouterProjection,
      ).mockResolvedValue({
        schemaVersion: 1,
        routerProviderId: plan.id,
        state: "pending",
        dependencyFingerprint: "foreign-catalog",
        generatedAt: "2026-09-23T03:00:00Z",
        warnings: [],
        routes: [],
        lastErrorCode: "projection_live_drift",
      });
      vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
        source: "openai_codex_models_json",
        fetchedAt: "2026-09-23T03:00:00Z",
        modelCount: 1,
        usedStaleCache: false,
        projectionApplied: false,
        projectionReason: reason,
        projectionError: error,
        projectionStatus: null,
        refreshError: null,
      });
      await renderOfficialCatalogStatus(source, plan);
      const actionHint = /Use Force refresh official model catalog above/;
      await screen.findByText(actionHint);

      await userEvent.setup().click(
        screen.getByRole("button", {
          name: "Force refresh official model catalog",
        }),
      );

      expect(await screen.findByText(new RegExp(error))).toBeInTheDocument();
      expect(
        screen.getByText("MultiRouter catalog projection: Pending sync"),
      ).toBeInTheDocument();
      expect(screen.queryByText(actionHint)).not.toBeInTheDocument();
      expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledOnce();
    },
  );

  it("disables request-log polling in Status views that do not read logs", async () => {
    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [],
        isProxyRunning: false,
        isCodexTakeoverActive: false,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    const user = userEvent.setup();
    const expectLogsEnabled = (enabled: boolean) =>
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          options: { enabled, refetchInterval: 30000 },
        }),
      );
    expectLogsEnabled(true);
    await user.click(screen.getByRole("button", { name: /^Routing/ }));
    expectLogsEnabled(false);
    await user.click(screen.getByRole("button", { name: /^Protocol/ }));
    expectLogsEnabled(true);
    await user.click(screen.getByRole("button", { name: /^Debug/ }));
    expectLogsEnabled(false);
    await user.click(screen.getByRole("button", { name: /^Traffic/ }));
    expectLogsEnabled(true);
  });

  it("syncs only Codex session usage without invalidating the event-owned queries", async () => {
    const { queryClient } = renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [],
        isProxyRunning: false,
        isCodexTakeoverActive: false,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: /^Traffic/ }));
    await user.click(
      screen.getByRole("button", { name: /Sync session usage now/i }),
    );
    expect(
      await screen.findByText("Codex session usage is up to date"),
    ).toBeInTheDocument();
    expect(usageApi.syncSessionUsage).toHaveBeenCalledOnce();
    expect(usageApi.syncSessionUsage).toHaveBeenCalledWith("codex");
    expect(invalidate).not.toHaveBeenCalledWith({ queryKey: ["usage"] });
  });

  it("shows a visible result after refreshing multirouter validation state", async () => {
    const source: Provider = {
      id: "codex-refresh-source",
      name: "Refresh Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "refresh-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);

    const readProxyStatus = vi.fn(async () => ({}));
    function ObservedProxyStatus() {
      useQuery({ queryKey: ["proxyStatus"], queryFn: readProxyStatus });
      return null;
    }
    renderWorkspace(
      React.createElement(
        React.Fragment,
        null,
        React.createElement(ObservedProxyStatus),
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "status",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      ),
    );
    await waitFor(() => expect(readProxyStatus).toHaveBeenCalledTimes(1));

    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "Refresh validation" }));

    await waitFor(() =>
      expect(
        screen.getByText(/Validation status refreshed/i),
      ).toBeInTheDocument(),
    );
    expect(readProxyStatus).toHaveBeenCalledTimes(2);
  });

  it.each([true, false])(
    "reports the active legacy catalog refresh when the selected Router is active: %s",
    async (selectedRouterIsActive) => {
      const source: Provider = {
        id: "official-refresh-source",
        name: "Official Source",
        category: "custom",
        settingsConfig: { modelCatalog: { models: [{ model: "gpt-6-sol" }] } },
      };
      const plan: Provider = {
        id: "legacy-official-refresh",
        name: "Legacy router",
        category: "custom",
        settingsConfig: {
          codexRouting: { enabled: true, routes: [] },
        },
      };
      vi.mocked(
        providersApi.inspectCodexMultiRouterProjection,
      ).mockRejectedValue(
        new Error("Expected a schema-v2 MultiRouter provider"),
      );
      vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
        source: "openai_codex_models_json",
        fetchedAt: "2026-09-23T03:00:00Z",
        modelCount: 11,
        usedStaleCache: false,
        projectionApplied: true,
        projectionReason: null,
        projectionError: null,
        projectionStatus: null,
        refreshError: null,
      });
      await renderOfficialCatalogStatus(
        source,
        plan,
        true,
        selectedRouterIsActive ? plan.id : "other-legacy-router",
      );
      await userEvent.setup().click(
        screen.getByRole("button", {
          name: "Force refresh official model catalog",
        }),
      );
      expect(
        await screen.findByText("Active MultiRouter catalog refreshed"),
      ).toBeInTheDocument();
      expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledOnce();
      expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledWith(plan.id);
      expect(
        providersApi.inspectCodexMultiRouterProjection,
      ).not.toHaveBeenCalled();
      expect(screen.queryByText(/Pending sync/)).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "Resync catalog" }),
      ).not.toBeInTheDocument();
      expect(screen.getByText(/11 models/)).toBeInTheDocument();
      expect(screen.getByText(/2026-09-23T03:00:00Z/)).toBeInTheDocument();
    },
  );

  it("uses the returned live owner after a Router switch during official refresh", async () => {
    const source: Provider = {
      id: "refresh-switch-source",
      name: "Refresh switch source",
      settingsConfig: { modelCatalog: { models: [{ model: "worker" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const activeProjection: CodexRoutingProjectionStatus = {
      schemaVersion: 1,
      routerProviderId: "new-live-router",
      state: "ready",
      dependencyFingerprint: "active-fingerprint",
      generatedAt: "2026-09-23T03:00:00Z",
      warnings: [],
      routes: [],
    };
    const selectedProjection = {
      ...activeProjection,
      routerProviderId: plan.id,
    };
    const inactiveProjection: CodexRoutingProjectionStatus = {
      ...selectedProjection,
      state: "not_required",
    };
    const inspect = vi
      .mocked(providersApi.inspectCodexMultiRouterProjection)
      .mockResolvedValueOnce(selectedProjection)
      .mockResolvedValueOnce(inactiveProjection);
    vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
      source: "openai_codex_models_json",
      fetchedAt: "2026-09-23T03:00:00Z",
      modelCount: 1,
      usedStaleCache: false,
      projectionApplied: true,
      projectionReason: null,
      projectionError: null,
      projectionStatus: activeProjection,
      refreshError: null,
    });
    const { queryClient } = await renderOfficialCatalogStatus(source, plan);
    const selectedQueryKey = codexMultiRouterProjectionQueryKey(plan.id);
    await waitFor(() =>
      expect(queryClient.getQueryData(selectedQueryKey)).toEqual(
        selectedProjection,
      ),
    );
    queryClient.setQueryData(
      orchestrationProjectionQuery.queryKey,
      selectedProjection,
    );

    await userEvent.setup().click(
      screen.getByRole("button", {
        name: "Force refresh official model catalog",
      }),
    );

    expect(
      await screen.findByText("Official snapshot refreshed"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "MultiRouter catalog projection: Generated on activation",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("Active MultiRouter catalog refreshed"),
    ).not.toBeInTheDocument();
    expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledOnce();
    expect(inspect.mock.calls).toEqual([[plan.id], [plan.id]]);
    expect(queryClient.getQueryData(selectedQueryKey)).toEqual(
      inactiveProjection,
    );
    expect(
      queryClient.getQueryData(
        codexMultiRouterProjectionQueryKey(activeProjection.routerProviderId),
      ),
    ).toEqual(activeProjection);
    expect(
      queryClient.getQueryData(orchestrationProjectionQuery.queryKey),
    ).toEqual(activeProjection);
  });

  it("clears an inactive refresh result when the selected Router becomes active", async () => {
    const source: Provider = {
      id: "inactive-refresh-source",
      name: "Inactive refresh source",
      category: "custom",
      settingsConfig: { modelCatalog: { models: [{ model: "test-model" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const inactiveProjection: CodexRoutingProjectionStatus = {
      schemaVersion: 1,
      routerProviderId: plan.id,
      state: "not_required",
      dependencyFingerprint: "inactive-fingerprint",
      generatedAt: "2026-09-23T03:00:00Z",
      warnings: [],
      routes: [],
    };
    vi.mocked(providersApi.inspectCodexMultiRouterProjection).mockResolvedValue(
      inactiveProjection,
    );
    vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
      source: "openai_codex_models_json",
      fetchedAt: "2026-09-23T03:00:00Z",
      modelCount: 1,
      usedStaleCache: false,
      projectionApplied: false,
      projectionReason: "requested_router_not_active",
      projectionError: "The selected Codex MultiRouter is inactive",
      projectionStatus: null,
      refreshError: null,
    });
    const { queryClient, switchActiveProvider } =
      await renderOfficialCatalogStatus(source, plan, true, "other-router");
    await screen.findByText(
      "MultiRouter catalog projection: Generated on activation",
    );

    fireEvent.click(
      screen.getByRole("button", {
        name: "Force refresh official model catalog",
      }),
    );
    const inactiveError = /The selected Codex MultiRouter is inactive/;
    expect(await screen.findByText(inactiveError)).toBeInTheDocument();

    await switchActiveProvider(plan.id);
    queryClient.setQueryData(codexMultiRouterProjectionQueryKey(plan.id), {
      ...inactiveProjection,
      state: "ready",
    });

    expect(
      await screen.findByText("MultiRouter catalog projection: Synchronized"),
    ).toBeInTheDocument();
    expect(screen.queryByText(inactiveError)).not.toBeInTheDocument();
    expect(screen.getByText("Official snapshot refreshed")).toBeInTheDocument();
  });

  it.each([
    [
      "2026-09-22T03:00:00Z",
      "Saved official snapshot · 9 models · 2026-09-22T03:00:00Z",
    ],
    [null, "Saved official snapshot · 9 models"],
  ])(
    "shows upstream failure and a synchronized live catalog from a saved snapshot with timestamp %s",
    async (fetchedAt, expectedDetails) => {
      const source: Provider = {
        id: "stale-refresh-source",
        name: "Stale Source",
        category: "custom",
        settingsConfig: { modelCatalog: { models: [{ model: "gpt-6-sol" }] } },
      };
      const plan = createDraftRoutingPlan([source], [source]);
      vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
        source: "stale_cache",
        fetchedAt,
        modelCount: 9,
        usedStaleCache: true,
        projectionApplied: true,
        projectionReason: null,
        projectionError: null,
        projectionStatus: {
          schemaVersion: 1,
          routerProviderId: plan.id,
          state: "ready",
          dependencyFingerprint: "cached-fingerprint",
          generatedAt: "2026-09-23T03:00:00Z",
          warnings: [],
          routes: [],
        },
        refreshError: "upstream unavailable",
      });
      await renderOfficialCatalogStatus(source, plan);
      await userEvent.setup().click(
        screen.getByRole("button", {
          name: "Force refresh official model catalog",
        }),
      );
      await waitFor(() =>
        expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledTimes(1),
      );
      expect(
        await screen.findByText("MultiRouter catalog projection: Synchronized"),
      ).toBeInTheDocument();
      expect(
        screen.getByText("Official snapshot refresh failed"),
      ).toBeInTheDocument();
      expect(screen.getByText(expectedDetails)).toBeInTheDocument();
      expect(screen.getByText(/Upstream refresh failed/)).toBeInTheDocument();
    },
  );

  it("reports a successful upstream refresh and unconfirmed local output separately", async () => {
    const source: Provider = {
      id: "projection-error-source",
      name: "Projection Error Source",
      category: "custom",
      settingsConfig: { modelCatalog: { models: [{ model: "gpt-6-sol" }] } },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    vi.mocked(providersApi.inspectCodexMultiRouterProjection).mockResolvedValue(
      {
        schemaVersion: 1,
        routerProviderId: plan.id,
        state: "pending",
        dependencyFingerprint: "unconfirmed-fingerprint",
        generatedAt: "2026-09-23T03:00:00Z",
        warnings: [],
        routes: [],
        lastErrorCode: "projection_live_drift",
      },
    );
    vi.mocked(refreshCodexOfficialModelCatalog).mockResolvedValueOnce({
      source: "openai_codex_models_json",
      fetchedAt: "2026-09-23T03:00:00Z",
      modelCount: 11,
      usedStaleCache: false,
      projectionApplied: false,
      projectionReason: "projection_outputs_unconfirmed",
      projectionError:
        "CCSwitchMulti could not confirm the generated Codex catalog outputs",
      projectionStatus: null,
      refreshError: null,
    });
    await renderOfficialCatalogStatus(source, plan);
    await userEvent.setup().click(
      screen.getByRole("button", {
        name: "Force refresh official model catalog",
      }),
    );
    await waitFor(() =>
      expect(refreshCodexOfficialModelCatalog).toHaveBeenCalledTimes(1),
    );
    expect(
      await screen.findByText("Official snapshot refreshed"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/could not confirm the generated Codex catalog outputs/),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/to retry the live catalog update/),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Upstream refresh failed/),
    ).not.toBeInTheDocument();
  });

  // Unlock model picker是 issue #10 的关键Restore动作，必须同时固定提示文案和真实 API 调用。
  it("explains and triggers the Codex model picker unlock action", async () => {
    const source: Provider = {
      id: "codex-unlock-source",
      name: "Unlock Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "unlock-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    vi.mocked(proxyApi.unlockCodexModelPicker).mockResolvedValueOnce({
      attemptedPorts: [9222],
      debugPort: 9222,
      targetId: "target-1",
      targetTitle: "Codex",
      targetUrl: "app://codex",
      modelCount: 1,
      modelNames: ["unlock-model"],
      injected: true,
      launched: false,
      codexExecutable: null,
      message: "已注入模型菜单白名单",
    });

    const i18n = await createLocalizedTestI18n();
    renderWorkspace(
      React.createElement(
        I18nextProvider,
        { i18n },
        React.createElement(CodexRouterWorkspacePage, {
          providers: [source, plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "status",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      ),
    );

    const unlockHint =
      /Use Unlock model picker to check the running Codex Desktop first\. CCSwitchMulti also checks automatically when Codex takeover is enabled or confirmed\./i;
    const unlockButton = screen.getByRole("button", {
      name: "Unlock model picker",
    });
    expect(screen.getByText(unlockHint)).toBeInTheDocument();
    expect(unlockButton.closest("[title]")).toHaveAttribute(
      "title",
      "Checks the Codex Desktop connection and repairs its model picker. If Desktop is closed, CCSwitchMulti can start it with the required connection.",
    );
    expect(screen.queryByText(/fully (exit|quit) Codex Desktop/i)).toBeNull();

    await userEvent.setup().click(unlockButton);

    await waitFor(() =>
      expect(proxyApi.unlockCodexModelPicker).toHaveBeenCalledTimes(1),
    );
    expect(proxyApi.unlockCodexModelPicker).toHaveBeenCalledWith();
    expect(
      screen.getByText("Model picker allowlist injected"),
    ).toBeInTheDocument();
    expect(screen.queryByText(unlockHint)).not.toBeInTheDocument();
  });

  // Desktop 主程序发现属于后端自动探测；前端只展示诊断路径，不记忆也不回传 exe。
  it("keeps Codex Desktop executable discovery owned by the backend", async () => {
    const source: Provider = {
      id: "codex-desktop-retry-source",
      name: "Desktop Retry Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "desktop-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const codexExecutable =
      "C:\\Program Files\\WindowsApps\\OpenAI.Codex_26.623.141536.0_x64__2p2nqsd0c76g0\\app\\Codex.exe";
    const connectionResults = [
      {
        debugPort: null,
        launched: false,
        message:
          "Codex Desktop is running without a debugging port. Fully quit Codex Desktop, then use Unlock model picker to relaunch it.",
        needsExit: true,
      },
      {
        debugPort: 45129,
        launched: false,
        message:
          "Codex Desktop is still connecting. Try Unlock model picker again.",
        needsExit: false,
      },
      {
        debugPort: null,
        launched: false,
        message:
          "Could not verify the Codex Desktop connection. Try checking again.",
        needsExit: false,
      },
      {
        debugPort: 9229,
        launched: true,
        message: "Codex Desktop was launched. Its renderer is still starting.",
        needsExit: false,
      },
    ];
    const unlock = vi.mocked(proxyApi.unlockCodexModelPicker);
    for (const { debugPort, launched, message } of connectionResults) {
      unlock.mockResolvedValueOnce({
        attemptedPorts: [debugPort ?? 9229],
        debugPort,
        targetId: null,
        targetTitle: null,
        targetUrl: null,
        modelCount: 1,
        modelNames: ["desktop-model"],
        injected: false,
        launched,
        codexExecutable,
        message,
      });
    }
    unlock.mockResolvedValueOnce({
      attemptedPorts: [9229],
      debugPort: 9229,
      targetId: "desktop-target",
      targetTitle: "Codex",
      targetUrl: "app://codex",
      modelCount: 1,
      modelNames: ["desktop-model"],
      injected: true,
      launched: true,
      codexExecutable,
      message: "Codex Desktop model picker whitelist patch was injected.",
    });

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    const unlockButton = screen.getByRole("button", {
      name: "Unlock model picker",
    });
    const exitAdvice = /fully (?:quit|exit) Codex Desktop/i;
    expect(screen.queryByText(exitAdvice)).not.toBeInTheDocument();

    for (const { message, needsExit } of connectionResults) {
      await user.click(unlockButton);
      expect(await screen.findByText(message)).toBeInTheDocument();
      expect(
        screen.getByText("Model picker allowlist not injected"),
      ).toBeInTheDocument();
      expect(
        screen.getByText(/Codex Desktop main process/),
      ).toBeInTheDocument();
      expect(screen.queryAllByText(exitAdvice)).toHaveLength(needsExit ? 1 : 0);
    }

    await user.click(unlockButton);

    await waitFor(() =>
      expect(unlock).toHaveBeenCalledTimes(connectionResults.length + 1),
    );
    expect(unlock.mock.calls).toEqual(
      Array.from({ length: connectionResults.length + 1 }, () => []),
    );
    expect(
      screen.getByText("Model picker allowlist injected"),
    ).toBeInTheDocument();
  });

  it("supersedes unlock and guardian restart advice with the current Desktop connection", async () => {
    const user = userEvent.setup();
    const plan = createDraftRoutingPlan([], []);
    const i18n = await createLocalizedTestI18n();
    const exitDescription = i18n.t(
      "streamRetry.usageLimitResume.errors.desktopNotLinked.description",
    );
    const unconfirmedStatus = i18n.t(
      "streamRetry.usageLimitResume.errors.observerUnavailable.status",
    );
    const noListener = {
      active: true,
      codexRunning: true,
      cdpAvailable: false,
      desktopConnectionState: "noListener",
      injectedTargetCount: 0,
      injected: false,
      lastEvent: "",
      message: "Missing Desktop listener",
    } as const;
    const readGuardian = vi.mocked(proxyApi.getCodexGuardianStatus);
    readGuardian.mockResolvedValue(noListener);
    const oldAdvice = "Fully quit Codex Desktop and repeat the unlock.";
    vi.mocked(proxyApi.unlockCodexModelPicker)
      .mockResolvedValueOnce({
        attemptedPorts: [9229],
        debugPort: null,
        targetId: null,
        targetTitle: null,
        targetUrl: null,
        modelCount: 0,
        modelNames: [],
        injected: false,
        launched: false,
        codexExecutable: null,
        message: oldAdvice,
      })
      .mockRejectedValueOnce(new Error("Desktop check failed"));
    const { queryClient } = renderWorkspace(
      React.createElement(
        I18nextProvider,
        { i18n },
        React.createElement(CodexRouterWorkspacePage, {
          providers: [plan],
          isProxyRunning: true,
          isCodexTakeoverActive: true,
          activeProviderId: plan.id,
          initialProviderId: plan.id,
          initialTab: "status",
          onEditProvider: vi.fn(),
          onDeletePlan: vi.fn(),
          onCreateProvider: vi.fn(),
        }),
      ),
    );
    const refreshGuardian = () =>
      act(() =>
        queryClient.invalidateQueries({ queryKey: ["codexGuardianStatus"] }),
      );
    const unlockButton = screen.getByRole("button", {
      name: "Unlock model picker",
    });
    expect(await screen.findByText(exitDescription)).toBeVisible();
    await user.click(unlockButton);
    expect(await screen.findByText(oldAdvice)).toBeVisible();

    readGuardian.mockRejectedValueOnce(
      new Error("Guardian status unavailable"),
    );
    await refreshGuardian();
    expect(await screen.findByText(unconfirmedStatus)).toBeVisible();
    expect(screen.queryByText(exitDescription)).toBeNull();
    expect(screen.queryByText(oldAdvice)).toBeNull();

    readGuardian.mockResolvedValue({
      ...noListener,
      cdpAvailable: true,
      desktopConnectionState: "connected",
      message: "Desktop renderer verified",
    });
    await refreshGuardian();
    expect(await screen.findByText("Desktop renderer verified")).toBeVisible();
    expect(screen.queryByText(oldAdvice)).toBeNull();

    await user.click(unlockButton);
    expect(await screen.findByText(/Model picker unlock failed/)).toBeVisible();
    expect(
      screen.queryByText("Model picker allowlist not injected"),
    ).toBeNull();
  });

  // 找不到 Desktop 时只展示失败原因，避免把 CCSwitchMulti portable 误解成 Codex Desktop portable。
  it("shows unlock failures without offering a manual Codex.exe picker", async () => {
    const source: Provider = {
      id: "codex-desktop-missing-source",
      name: "Desktop Missing Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "missing-desktop-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    vi.mocked(proxyApi.unlockCodexModelPicker).mockRejectedValueOnce(
      new Error(
        "Codex Desktop executable was not found. Install the Codex Windows app from Microsoft Store.",
      ),
    );

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, plan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: plan.id,
        initialProviderId: plan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "Unlock model picker" }),
    );

    await waitFor(() =>
      expect(
        screen.getByText(/Model picker unlock failed/),
      ).toBeInTheDocument(),
    );
    expect(proxyApi.unlockCodexModelPicker).toHaveBeenCalledWith();
    expect(
      screen.queryByRole("button", {
        name: "Unlock after selecting Codex.exe",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/ccswitch\.codexDesktopExecutablePath/),
    ).not.toBeInTheDocument();
  });

  // 即使最近一条 Codex 代理日志成功，只要它没有命中当前 MultiRouter 方案的 route，
  // 就不能显示当前方案已通过真实请求验证。
  it("does not show runtime validation success when the latest request is outside the selected route", async () => {
    const source: Provider = {
      id: "codex-online-source",
      name: "Online Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "test-model" }],
        },
      },
    };
    const unrelatedSource: Provider = {
      id: "codex-unrelated-source",
      name: "Unrelated Source",
      category: "custom",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "other-model" }],
        },
      },
    };
    const plan = createDraftRoutingPlan([source], [source]);
    const routes = [
      normalizeCodexRouteForSave(
        {
          label: source.name,
          targetProviderId: source.id,
          match: { models: ["test-model"] },
        },
        0,
        new Set<string>(),
      ),
    ];
    const routedPlan: Provider = {
      ...plan,
      settingsConfig: {
        ...plan.settingsConfig,
        codexRouting: {
          enabled: true,
          defaultRouteId: routes[0].id,
          routes,
        },
      },
    };
    requestLogsFixture.value = {
      data: {
        data: [
          createCodexProxyLog({
            providerId: unrelatedSource.id,
            providerName: unrelatedSource.name,
            model: "other-model",
            requestModel: "other-model",
            statusCode: 200,
          }),
        ],
        total: 1,
        page: 0,
        pageSize: 500,
      },
      isLoading: false,
    };

    renderWorkspace(
      React.createElement(CodexRouterWorkspacePage, {
        providers: [source, unrelatedSource, routedPlan],
        isProxyRunning: true,
        isCodexTakeoverActive: true,
        activeProviderId: routedPlan.id,
        initialProviderId: routedPlan.id,
        initialTab: "status",
        onEditProvider: vi.fn(),
        onDeletePlan: vi.fn(),
        onCreateProvider: vi.fn(),
      }),
    );

    await waitFor(() =>
      expect(screen.getByText("Success 200")).toBeInTheDocument(),
    );
    expect(
      screen.queryByText("Current plan succeeded"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("MultiRouter verified with a real request"),
    ).not.toBeInTheDocument();
  });
});
