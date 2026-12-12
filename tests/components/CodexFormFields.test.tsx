import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { useState, type ReactNode } from "react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { CodexFormFields } from "@/components/providers/forms/CodexFormFields";
import { codexProviderPresets } from "@/config/codexProviderPresets";
import { providersApi } from "@/lib/api/providers";
import { fetchModelsForConfig } from "@/lib/api/model-fetch";
import { preflightCodexProviderProtocolCompatibility } from "@/lib/api/protocol-compatibility";
import type {
  CodexProtocolCompatibilityRecord,
  CodexProtocolProbeProgressEvent,
  CodexProtocolTransport,
  CodexProviderEditorSnapshot,
  CodexProviderProtocolPreflightOutcome,
} from "@/lib/api/protocol-compatibility";
import type {
  CodexApiKeyGroup,
  CodexApiKeyGroupMode,
  CodexApiFormat,
  CodexCatalogModel,
  CodexChatReasoning,
  CodexHistoryReplay,
  CodexProtocolMode,
  CodexProtocolOverride,
  CodexReasoningProjection,
  CodexReasoningEffort,
  CodexRoutingConfig,
  CodexToolSchemaDialect,
  PromptCacheRoutingMode,
} from "@/types";
import type {
  CodexModelReasoningResolution,
  CodexReasoningDiscoveryOutcome,
} from "@/types/codexSubagentV2";

const reasoningApiMocks = vi.hoisted(() => ({
  resolve: vi.fn(),
  resolveBatch: vi.fn(),
  resolveSingle: vi.fn(),
  trigger: vi.fn(),
}));

vi.mock("@/lib/api/providers", () => ({
  providersApi: { bindCodexPresetReasoningEvidence: vi.fn() },
}));

vi.mock("@/lib/api/codexSubagentV2", () => ({
  codexSubagentV2Api: {
    resolveModelReasoningCapability: reasoningApiMocks.resolveSingle,
    resolveModelReasoningCapabilities: reasoningApiMocks.resolveBatch,
    triggerModelReasoningDetection: reasoningApiMocks.trigger,
  },
}));

vi.mock("react-i18next", async (importOriginal) => {
  const { default: en } = await import("@/i18n/locales/en.json");
  const catalogueTranslations: Record<string, string> = en.catalogBrowser;
  return {
    ...(await importOriginal<typeof import("react-i18next")>()),
    useTranslation: () => ({
      t: (
        _key: string,
        options?: Record<string, unknown> & { defaultValue?: string },
      ) => {
        const translation = _key.startsWith("catalogBrowser.")
          ? catalogueTranslations[_key.slice("catalogBrowser.".length)]
          : undefined;
        const template = options?.defaultValue ?? translation ?? _key;
        if (typeof template !== "string") return template;
        return template.replace(/\{\{(\w+)\}\}/g, (_match, name: string) =>
          String(options?.[name] ?? `{{${name}}}`),
        );
      },
    }),
  };
});

vi.mock("@/lib/api/model-fetch", () => ({
  fetchModelsForConfig: vi.fn(),
  probeCodexChatForConfig: vi.fn(),
  probeCodexResponsesForConfig: vi.fn(),
  showFetchModelsError: vi.fn(),
}));

vi.mock("@/lib/api/protocol-compatibility", () => ({
  preflightCodexProviderProtocolCompatibility: vi.fn(),
}));

vi.mock("@/components/ui/form", () => ({
  FormLabel: ({ children }: { children: ReactNode }) => (
    <label>{children}</label>
  ),
}));

beforeEach(() => {
  vi.useRealTimers();
  vi.mocked(fetchModelsForConfig).mockReset();
  vi.mocked(preflightCodexProviderProtocolCompatibility).mockReset();
  Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
    configurable: true,
    writable: true,
    value: vi.fn(),
  });
  vi.mocked(providersApi.bindCodexPresetReasoningEvidence).mockReset();
  reasoningApiMocks.resolve.mockReset();
  reasoningApiMocks.resolveBatch.mockReset();
  reasoningApiMocks.resolveSingle.mockReset();
  reasoningApiMocks.trigger.mockReset();
  reasoningApiMocks.resolve.mockImplementation(
    async (_settings, _provider, model) =>
      createUnknownReasoningResolution(model),
  );
  reasoningApiMocks.resolveSingle.mockImplementation(
    (settings, provider, model) =>
      reasoningApiMocks.resolve(settings, provider, model),
  );
  reasoningApiMocks.resolveBatch.mockImplementation(
    (settings, provider, models: string[]) =>
      Promise.all(
        models.map((model) =>
          reasoningApiMocks.resolve(settings, provider, model),
        ),
      ),
  );
});

function createUnknownReasoningResolution(
  model: string,
): CodexModelReasoningResolution {
  return {
    model,
    capability: null,
    source: "unknown",
    fingerprint: "",
    resolved: {
      supportKind: "unknown",
      confidence: "unverified",
      codexSelectableEfforts: [],
      providerAcceptedEfforts: [],
      providerDefaultEffort: null,
      disableAllowed: false,
      effortMap: {},
    },
    hasDetectionCandidate: false,
    detection: null,
  };
}

function createSupportedReasoningResolution(
  model: string,
  efforts: CodexReasoningEffort[],
  defaultEffort: CodexReasoningEffort,
  ultra = false,
): CodexModelReasoningResolution {
  return {
    ...createUnknownReasoningResolution(model),
    source: "user",
    fingerprint: `declared-${model}`,
    capability: {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: efforts,
      defaultEffort,
      disableAllowed: false,
      upstream: { format: "string", parameter: "reasoning_effort" },
    },
    resolved: {
      supportKind: "effort_levels",
      confidence: "declared",
      codexSelectableEfforts: ultra ? [...efforts, "ultra"] : efforts,
      providerAcceptedEfforts: efforts,
      providerDefaultEffort: defaultEffort,
      disableAllowed: false,
      effortMap: ultra ? { ultra: "max" } : {},
      codexUltraOrchestrationEnabled: ultra,
    },
  };
}

function createDetectedReasoningOutcome(
  model: string,
): Extract<CodexReasoningDiscoveryOutcome, { found: unknown }> {
  return {
    found: {
      providerKey: "codex-thirdparty",
      model,
      fetchedAt: 1_700_000_000_000,
      source: "openrouter_api",
      evidenceScope: {
        transportFingerprint: "detected-provider-transport",
        model,
      },
      reasoning: {
        supportedEfforts: ["low", "high"],
        upstreamFormat: "string",
        upstreamParameter: "reasoning_effort",
        outputFormat: "reasoning_content",
        defaultEffort: "high",
        mandatory: false,
        defaultEnabled: true,
      },
    },
  };
}

function createDeepProbeRecord(
  model: string,
  selectedTransport: CodexProtocolTransport | null,
  readiness: "verified" | "partial" | "unverified" = "verified",
): CodexProtocolCompatibilityRecord {
  const passed = selectedTransport ? "passed" : "failed";
  return {
    probeVersion: 1,
    target: {
      provider_id: "codex-thirdparty",
      route_id: null,
      public_model: model,
      upstream_model: model,
      transport: selectedTransport ?? "open_ai_responses",
      endpoint_fingerprint: "redacted-endpoint",
      authentication_kind: "bearer",
      credential_fingerprint: "redacted-credential",
      request_policy_fingerprint: "redacted-policy",
    },
    result: {
      selected_transport: selectedTransport,
      readiness,
      branches: (["open_ai_responses", "open_ai_chat"] as const).map(
        (transport) => ({
          assessment: {
            transport,
            baseline: transport === selectedTransport ? passed : "failed",
            streaming: transport === selectedTransport ? passed : "skipped",
            forced_tool: transport === selectedTransport ? passed : "skipped",
            continuation: transport === selectedTransport ? passed : "skipped",
          },
          reasoning_shape: {
            semantic:
              transport === selectedTransport
                ? ("readable" as const)
                : ("none" as const),
            source:
              transport === selectedTransport
                ? transport === "open_ai_chat"
                  ? ("reasoning_content" as const)
                  : ("native_responses" as const)
                : ("none" as const),
            pre_tool_visible_content: "absent" as const,
          },
        }),
      ),
    },
    testedAt: 1_700_000_000,
    expiresAt: 1_700_086_400,
  };
}

function createDeepProbeOutcome(
  records: CodexProtocolCompatibilityRecord[],
): CodexProviderProtocolPreflightOutcome {
  return {
    provider: {
      id: "codex-thirdparty",
      name: "Third party",
      settingsConfig: {},
    },
    adaptationPreview: {
      persistence: "single",
      status: records.every((record) => record.result.readiness === "verified")
        ? "ready"
        : "partial",
      effectiveTransport:
        records.every(
          (record) =>
            record.result.selected_transport ===
            records[0]?.result.selected_transport,
        ) && records[0]?.result.selected_transport
          ? records[0].result.selected_transport
          : "mixed",
      models: [],
    },
    records,
    observations: records,
    receiptIds: records.map(
      (record) => `receipt-${record.target.public_model}`,
    ),
    protocolApplied: records.every(
      (record) =>
        record.result.selected_transport ===
        records[0]?.result.selected_transport,
    ),
  };
}

function emitFinishedProgress(
  records: CodexProtocolCompatibilityRecord[],
  onProgress: (event: CodexProtocolProbeProgressEvent) => void,
) {
  for (const record of records) {
    const model = record.target.public_model;
    onProgress({ kind: "candidate_started", model });
    onProgress({
      kind: "candidate_finished",
      model,
      selectedTransport: record.result.selected_transport,
      readiness: record.result.readiness,
    });
  }
  onProgress({
    kind: "batch_finished",
    total: records.length,
    verified: records.filter((record) => record.result.readiness === "verified")
      .length,
    partial: records.filter((record) => record.result.readiness === "partial")
      .length,
    failed: records.filter((record) => record.result.readiness === "unverified")
      .length,
  });
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((nextResolve) => {
    resolve = nextResolve;
  });
  return { promise, resolve };
}

async function waitForReasoningResolution() {
  await act(async () => {
    await Promise.all(
      [
        ...reasoningApiMocks.resolveBatch.mock.results,
        ...reasoningApiMocks.resolveSingle.mock.results,
      ].map((result) => result.value),
    );
  });
}

async function applyModelSyncReview() {
  const review = await screen.findByRole("dialog", {
    name: "Review model sync",
  });
  fireEvent.click(
    within(review).getByRole("button", { name: "Apply to draft" }),
  );
}

function renderRoutingHarness(
  initialRouting?: CodexRoutingConfig,
  options: { shouldShowSpeedTest?: boolean } = {},
) {
  const onRoutingChange = vi.fn();
  let latestRouting: CodexRoutingConfig = initialRouting ?? {
    enabled: true,
    defaultRouteId: "",
    routes: [],
  };

  function Harness() {
    const [routing, setRouting] = useState<CodexRoutingConfig>(latestRouting);

    // 测试壳同步保存最新 route 配置，模拟 ProviderForm 对受控字段的回写。
    const handleRoutingChange = (next: CodexRoutingConfig) => {
      latestRouting = next;
      onRoutingChange(next);
      setRouting(next);
    };

    return (
      <CodexFormFields
        codexApiKey="sk-test"
        onApiKeyChange={vi.fn()}
        category="custom"
        shouldShowApiKeyLink={false}
        websiteUrl=""
        shouldShowSpeedTest={options.shouldShowSpeedTest ?? true}
        codexBaseUrl="https://api.example.com"
        onBaseUrlChange={vi.fn()}
        isFullUrl={false}
        onFullUrlChange={vi.fn()}
        isEndpointModalOpen={false}
        onEndpointModalToggle={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        takeoverEnabled={true}
        onTakeoverEnabledChange={vi.fn()}
        apiFormat="openai_chat"
        onApiFormatChange={vi.fn()}
        codexRouting={routing}
        onCodexRoutingChange={handleRoutingChange}
        speedTestEndpoints={[]}
        customUserAgent=""
        onCustomUserAgentChange={vi.fn()}
        localProxyHeadersOverride=""
        onLocalProxyHeadersOverrideChange={vi.fn()}
        localProxyBodyOverride=""
        onLocalProxyBodyOverrideChange={vi.fn()}
      />
    );
  }

  return {
    ...render(<Harness />),
    onRoutingChange,
    latestRouting: () => latestRouting,
  };
}

function renderCatalogHarness(
  initialCatalog: CodexCatalogModel[],
  options: {
    shouldShowSpeedTest?: boolean;
    providerName?: string;
    codexConfig?: string;
    partnerPromotionKey?: string;
    baseUrl?: string;
    apiFormat?: CodexApiFormat;
    apiKey?: string;
    planAccessKeyId?: string;
    planSecretAccessKey?: string;
    takeoverEnabled?: boolean;
    allowModelMenuProjectionToggle?: boolean;
    openAdvancedOptions?: boolean;
    presetCatalogModels?: CodexCatalogModel[];
    presetConfig?: string;
    customUserAgent?: string;
    headersOverride?: string;
    bodyOverride?: string;
    isFullUrl?: boolean;
    codexChatReasoning?: CodexChatReasoning;
    promptCacheRouting?: PromptCacheRoutingMode;
    protocolMode?: CodexProtocolMode;
    reasoningProjection?: CodexReasoningProjection;
    toolSchemaDialect?: CodexToolSchemaDialect;
    historyReplay?: CodexHistoryReplay;
    codexProviderEditorSnapshot?: CodexProviderEditorSnapshot;
    protocolOverrides?: Record<string, CodexProtocolOverride>;
    defaultModel?: string;
    apiKeyGroups?: CodexApiKeyGroup[];
  } = {},
) {
  const onCatalogChange = vi.fn();
  const onApiFormatChange = vi.fn();
  const onProtocolProbeReceiptIdsChange = vi.fn();
  let latestCatalog = initialCatalog;
  let updateCatalog: (next: CodexCatalogModel[]) => void;
  let updateConfig: (next: string) => void;
  let latestProtocolOverrides = options.protocolOverrides ?? {};
  let latestDefaultModel = options.defaultModel ?? "";

  function Harness() {
    const [catalog, setCatalog] = useState<CodexCatalogModel[]>(initialCatalog);
    const [apiKeyGroups, setApiKeyGroups] = useState(options.apiKeyGroups);
    const [apiKeyGroupMode, setApiKeyGroupMode] =
      useState<CodexApiKeyGroupMode>("isolated");
    const [codexConfig, setCodexConfig] = useState(options.codexConfig ?? "");
    updateConfig = setCodexConfig;
    updateCatalog = (next) => {
      latestCatalog = next;
      setCatalog(next);
    };
    const [apiFormat, setApiFormat] = useState<CodexApiFormat>(
      options.apiFormat ?? "openai_chat",
    );
    const [defaultModel, setDefaultModel] = useState(latestDefaultModel);
    const [protocolOverrides, setProtocolOverrides] = useState<
      Record<string, CodexProtocolOverride>
    >(latestProtocolOverrides);

    // 测试壳模拟 ProviderForm 对 modelCatalog 的受控回写。
    const handleCatalogChange = (next: CodexCatalogModel[]) => {
      latestCatalog = next;
      onCatalogChange(next);
      setCatalog(next);
    };

    return (
      <CodexFormFields
        providerId="codex-thirdparty"
        providerName={options.providerName}
        codexConfig={codexConfig}
        codexProviderEditorSnapshot={options.codexProviderEditorSnapshot}
        codexApiKey={options.apiKey ?? "sk-test"}
        onApiKeyChange={vi.fn()}
        apiKeyGroups={apiKeyGroups}
        onApiKeyGroupsChange={
          options.apiKeyGroups === undefined ? undefined : setApiKeyGroups
        }
        apiKeyGroupMode={apiKeyGroupMode}
        onApiKeyGroupModeChange={
          options.apiKeyGroups === undefined ? undefined : setApiKeyGroupMode
        }
        codexModel={defaultModel}
        onModelChange={
          options.defaultModel === undefined
            ? undefined
            : (model) => {
                latestDefaultModel = model;
                setDefaultModel(model);
              }
        }
        category="custom"
        shouldShowApiKeyLink={false}
        websiteUrl=""
        partnerPromotionKey={options.partnerPromotionKey}
        planAccessKeyId={options.planAccessKeyId}
        planSecretAccessKey={options.planSecretAccessKey}
        shouldShowSpeedTest={options.shouldShowSpeedTest ?? false}
        codexBaseUrl={options.baseUrl ?? "https://api.thirdparty.example/v1"}
        onBaseUrlChange={vi.fn()}
        isFullUrl={options.isFullUrl ?? false}
        onFullUrlChange={vi.fn()}
        isEndpointModalOpen={false}
        onEndpointModalToggle={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        takeoverEnabled={options.takeoverEnabled ?? true}
        onTakeoverEnabledChange={vi.fn()}
        allowModelMenuProjectionToggle={
          options.allowModelMenuProjectionToggle ?? true
        }
        apiFormat={apiFormat}
        onApiFormatChange={(nextApiFormat) => {
          onApiFormatChange(nextApiFormat);
          setApiFormat(nextApiFormat);
        }}
        catalogModels={catalog}
        presetCatalogModels={options.presetCatalogModels}
        presetConfig={options.presetConfig}
        onCatalogModelsChange={handleCatalogChange}
        spawnAgentModels={[]}
        onSpawnAgentModelsChange={vi.fn()}
        codexRouting={{ enabled: false, defaultRouteId: "", routes: [] }}
        speedTestEndpoints={[]}
        customUserAgent={options.customUserAgent ?? ""}
        onCustomUserAgentChange={vi.fn()}
        localProxyHeadersOverride={options.headersOverride ?? ""}
        onLocalProxyHeadersOverrideChange={vi.fn()}
        localProxyBodyOverride={options.bodyOverride ?? ""}
        onLocalProxyBodyOverrideChange={vi.fn()}
        codexChatReasoning={options.codexChatReasoning}
        promptCacheRouting={options.promptCacheRouting}
        protocolMode={options.protocolMode}
        protocolOverrides={protocolOverrides}
        onProtocolOverridesChange={(next) => {
          latestProtocolOverrides = next;
          setProtocolOverrides(next);
        }}
        reasoningProjection={options.reasoningProjection}
        toolSchemaDialect={options.toolSchemaDialect}
        historyReplay={options.historyReplay}
        onProtocolProbeReceiptIdsChange={onProtocolProbeReceiptIdsChange}
      />
    );
  }

  const renderResult = render(<Harness />);
  if (options.openAdvancedOptions ?? true) {
    fireEvent.click(screen.getByRole("button", { name: "Advanced settings" }));
  }

  return {
    ...renderResult,
    onCatalogChange,
    onApiFormatChange,
    onProtocolProbeReceiptIdsChange,
    latestCatalog: () => latestCatalog,
    latestProtocolOverrides: () => latestProtocolOverrides,
    latestDefaultModel: () => latestDefaultModel,
    updateCatalog: (next: CodexCatalogModel[]) =>
      act(() => updateCatalog(next)),
    updateConfig: (next: string) => act(() => updateConfig(next)),
  };
}

interface ReadinessIdentityState {
  baseUrl: string;
  apiKey: string;
  selectedAccountId: string | null;
  customUserAgent: string;
  headersOverride: string;
  apiFormat: CodexApiFormat;
  protocolMode: CodexProtocolMode;
  defaultModel: string;
  catalog: CodexCatalogModel[];
}

function renderReadinessIdentityHarness(
  overrides: Partial<ReadinessIdentityState> = {},
  editorSnapshot?: CodexProviderEditorSnapshot,
) {
  const initial: ReadinessIdentityState = {
    baseUrl: "https://old.example/v1",
    apiKey: "sk-old",
    selectedAccountId: "account-old",
    customUserAgent: "ccswitch-old",
    headersOverride: '{"X-Route":"old"}',
    apiFormat: "openai_chat",
    protocolMode: "auto",
    defaultModel: "model-a",
    catalog: [
      {
        model: "model-a",
        upstreamModel: "model-a",
        inputModalities: ["text"],
        supportsImage: false,
      },
    ],
    ...overrides,
  };
  const onApiFormatChange = vi.fn();
  const onProtocolProbeReceiptIdsChange = vi.fn();
  let patchIdentity: (patch: Partial<ReadinessIdentityState>) => void = () => {
    throw new Error("readiness identity harness is not mounted");
  };

  function Harness() {
    const [identity, setIdentity] = useState(initial);
    patchIdentity = (patch) =>
      setIdentity((current) => ({ ...current, ...patch }));

    return (
      <CodexFormFields
        providerId="identity-provider"
        providerName="Identity Provider"
        codexProviderEditorSnapshot={editorSnapshot}
        selectedXaiAccountId={identity.selectedAccountId}
        onXaiAccountSelect={vi.fn()}
        codexApiKey={identity.apiKey}
        onApiKeyChange={(apiKey) => patchIdentity({ apiKey })}
        category="custom"
        shouldShowApiKeyLink={false}
        websiteUrl=""
        shouldShowSpeedTest
        codexBaseUrl={identity.baseUrl}
        onBaseUrlChange={(baseUrl) => patchIdentity({ baseUrl })}
        isFullUrl={false}
        onFullUrlChange={vi.fn()}
        isEndpointModalOpen={false}
        onEndpointModalToggle={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        takeoverEnabled
        onTakeoverEnabledChange={vi.fn()}
        codexModel={identity.defaultModel}
        onModelChange={(defaultModel) => patchIdentity({ defaultModel })}
        apiFormat={identity.apiFormat}
        onApiFormatChange={(apiFormat) => {
          onApiFormatChange(apiFormat);
          patchIdentity({ apiFormat });
        }}
        protocolMode={identity.protocolMode}
        onProtocolModeChange={(protocolMode) => patchIdentity({ protocolMode })}
        catalogModels={identity.catalog}
        onCatalogModelsChange={(catalog) => patchIdentity({ catalog })}
        spawnAgentModels={[]}
        onSpawnAgentModelsChange={vi.fn()}
        codexRouting={{ enabled: false, defaultRouteId: "", routes: [] }}
        speedTestEndpoints={[]}
        customUserAgent={identity.customUserAgent}
        onCustomUserAgentChange={(customUserAgent) =>
          patchIdentity({ customUserAgent })
        }
        localProxyHeadersOverride={identity.headersOverride}
        onLocalProxyHeadersOverrideChange={(headersOverride) =>
          patchIdentity({ headersOverride })
        }
        localProxyBodyOverride=""
        onLocalProxyBodyOverrideChange={vi.fn()}
        onProtocolProbeReceiptIdsChange={onProtocolProbeReceiptIdsChange}
      />
    );
  }

  const renderResult = render(<Harness />);
  return {
    ...renderResult,
    onApiFormatChange,
    onProtocolProbeReceiptIdsChange,
    updateIdentity(patch: Partial<ReadinessIdentityState>) {
      act(() => patchIdentity(patch));
    },
  };
}

function renderAutoSplitHarness() {
  const onCatalogChange = vi.fn();
  const onRoutingChange = vi.fn();
  const onTakeoverEnabledChange = vi.fn();
  const onApiFormatChange = vi.fn();
  let latestRouting: CodexRoutingConfig = {
    enabled: false,
    defaultRouteId: "",
    routes: [],
  };
  let latestCatalog: CodexCatalogModel[] = [];

  function Harness() {
    const [catalog, setCatalog] = useState<CodexCatalogModel[]>([]);
    const [routing, setRouting] = useState<CodexRoutingConfig>(latestRouting);

    /// 测试壳同时接住 catalog 和 routing 回写，模拟第一次配置 provider 时的受控状态。
    const handleCatalogChange = (next: CodexCatalogModel[]) => {
      latestCatalog = next;
      onCatalogChange(next);
      setCatalog(next);
    };
    const handleRoutingChange = (next: CodexRoutingConfig) => {
      latestRouting = next;
      onRoutingChange(next);
      setRouting(next);
    };

    return (
      <CodexFormFields
        providerId="relay-provider"
        providerName="Relay"
        codexApiKey="sk-relay"
        onApiKeyChange={vi.fn()}
        category="custom"
        shouldShowApiKeyLink={false}
        websiteUrl=""
        shouldShowSpeedTest={false}
        codexBaseUrl="https://relay.example/v1"
        onBaseUrlChange={vi.fn()}
        isFullUrl={false}
        onFullUrlChange={vi.fn()}
        isEndpointModalOpen={false}
        onEndpointModalToggle={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        takeoverEnabled={true}
        onTakeoverEnabledChange={onTakeoverEnabledChange}
        apiFormat="openai_chat"
        onApiFormatChange={onApiFormatChange}
        catalogModels={catalog}
        onCatalogModelsChange={handleCatalogChange}
        spawnAgentModels={[]}
        onSpawnAgentModelsChange={vi.fn()}
        codexRouting={routing}
        onCodexRoutingChange={handleRoutingChange}
        speedTestEndpoints={[]}
        customUserAgent=""
        onCustomUserAgentChange={vi.fn()}
        localProxyHeadersOverride=""
        onLocalProxyHeadersOverrideChange={vi.fn()}
        localProxyBodyOverride=""
        onLocalProxyBodyOverrideChange={vi.fn()}
      />
    );
  }

  const renderResult = render(<Harness />);
  fireEvent.click(screen.getByRole("button", { name: "Advanced settings" }));

  return {
    ...renderResult,
    latestRouting: () => latestRouting,
    latestCatalog: () => latestCatalog,
    onCatalogChange,
    onRoutingChange,
    onTakeoverEnabledChange,
    onApiFormatChange,
  };
}

describe("CodexFormFields local model routing", () => {
  it("keeps API key groups visible without opening Advanced settings", () => {
    renderCatalogHarness([], {
      openAdvancedOptions: false,
      apiKeyGroups: [
        {
          id: "deepseek-primary",
          apiKeys: ["sk-one", "sk-two"],
          models: ["deepseek-v4.1-flash"],
          strategy: "fixed",
        },
      ],
    });

    expect(screen.getByText("codexConfig.apiKeyGroupsTitle")).toBeVisible();
    expect(screen.getByLabelText("codexConfig.apiKeyGroupId")).toHaveValue(
      "deepseek-primary",
    );
    expect(screen.getByLabelText("codexConfig.apiKeyGroupKey")).toHaveValue(
      "sk-one, sk-two",
    );
    fireEvent.change(screen.getByLabelText("codexConfig.apiKeyGroupKey"), {
      target: { value: "sk-one, " },
    });
    expect(screen.getByLabelText("codexConfig.apiKeyGroupKey")).toHaveValue(
      "sk-one, ",
    );
  });

  it("gives a new API key group an unused default ID", () => {
    renderCatalogHarness([], {
      openAdvancedOptions: false,
      apiKeyGroups: [{ id: "group-2", apiKeys: [] }],
    });

    fireEvent.click(
      screen.getByRole("button", { name: "codexConfig.apiKeyGroupsAdd" }),
    );

    const groups = screen.getAllByLabelText("codexConfig.apiKeyGroupId");
    expect(groups[0]).toHaveValue("group-2");
    expect(groups[1]).toHaveValue("group-3");
  });

  it("updates catalog coverage as credential groups and their mode change", async () => {
    const user = userEvent.setup();
    renderCatalogHarness(
      [{ model: "picker-gpt", upstreamModel: "gpt-6" }, { model: "other" }],
      {
        openAdvancedOptions: false,
        providerName: "Sublyx",
        apiKeyGroups: [
          {
            id: "work",
            label: "Work",
            apiKeys: ["redacted-fixture"],
            models: ["gpt-6"],
          },
        ],
      },
    );

    const groupMode = screen.getByRole("combobox", {
      name: "codexConfig.apiKeyGroupMode",
    });
    const label = screen.getByLabelText("Group label (optional)");
    const strategy = screen.getByRole("combobox", { name: "Key strategy" });
    expect(groupMode.compareDocumentPosition(label)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    );
    expect(label).toHaveValue("Work");
    fireEvent.change(label, { target: { value: "Team" } });
    expect(label).toHaveValue("Team");
    expect(strategy).toHaveTextContent("Rotate keys in this group");
    const alias = "picker-gpt--codex-key-sublyx-work";
    expect(screen.getByText(alias)).toBeVisible();
    expect(screen.getByText("Matching catalog models (1)")).toBeVisible();
    expect(screen.queryByText("redacted-fixture")).toBeNull();

    fireEvent.change(screen.getByLabelText("Exact models, comma separated"), {
      target: { value: "unmatched" },
    });
    expect(screen.getByText("Matching catalog models (0)")).toBeVisible();
    expect(screen.queryByText(alias)).toBeNull();

    fireEvent.change(screen.getByLabelText("Model prefixes, comma separated"), {
      target: { value: "gpt-" },
    });
    expect(screen.getByText(alias)).toBeVisible();

    fireEvent.keyDown(groupMode, { key: "Enter" });
    await user.click(
      await screen.findByRole("option", {
        name: "codexConfig.apiKeyGroupModeRoundRobin",
      }),
    );
    expect(
      screen.getByText("Models using pooled keys").nextElementSibling,
    ).toHaveTextContent("1");
    expect(screen.queryByRole("combobox", { name: "Key strategy" })).toBeNull();
    expect(screen.queryByText(alias)).toBeNull();
  });

  it("keeps saved group bindings during catalog synchronization and edits", async () => {
    const alias = {
      model: "picker-gpt--codex-key-old-name-work",
      upstreamModel: "gpt-6",
      api_key_group_id: "work",
      api_key_group_generated: true,
    };
    const base = { model: "picker-gpt", upstreamModel: "gpt-6" };
    const { latestCatalog, updateCatalog } = renderCatalogHarness(
      [base, alias],
      {
        providerName: "Renamed provider",
        apiKeyGroups: [
          { id: "work", apiKeys: ["redacted-fixture"], models: ["gpt-6"] },
        ],
      },
    );
    expect(screen.getByText(alias.model, { selector: "code" })).toBeVisible();

    updateCatalog([base, { ...alias, api_key_group_id: "team" }]);
    expect(
      screen.getByText("picker-gpt--codex-key-renamed-provider-work"),
    ).toBeVisible();
    fireEvent.click(
      screen.getByRole("checkbox", { name: `Select ${alias.model}` }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Use only selected" }));

    await waitFor(() =>
      expect(latestCatalog()[1]).toMatchObject({
        model: alias.model,
        apiKeyGroupId: "team",
        apiKeyGroupGenerated: true,
      }),
    );
  });

  it("uses only staged models across filters while preserving the editable inventory and included-only pickers", async () => {
    const user = userEvent.setup();
    const { latestCatalog } = renderCatalogHarness(
      [
        {
          model: "first",
          upstreamModel: "wire-first",
          aliases: ["first-alias"],
          enabled: false,
        },
        { model: "second", upstreamModel: "wire-second" },
        { model: "unselected", upstreamModel: "wire-unselected" },
      ],
      { defaultModel: "" },
    );
    await waitForReasoningResolution();
    const search = screen.getByRole("searchbox", { name: "Search models" });
    fireEvent.change(search, { target: { value: "first-alias" } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select first" }));
    expect(latestCatalog()[0].enabled).toBe(false);
    fireEvent.change(search, { target: { value: "wire-second" } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select second" }));
    expect(screen.getByText("2 selected")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Use only selected" }),
    ).toBeVisible();
    expect(
      screen.queryByRole("menuitem", { name: "Use only selected" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Use only selected" }));
    await waitFor(() =>
      expect(latestCatalog().map((row) => row.enabled)).toEqual([
        true,
        true,
        false,
      ]),
    );
    expect(latestCatalog()).toHaveLength(3);
    expect(latestCatalog()[0].aliases).toEqual(["first-alias"]);
    expect(screen.getByText("0 selected")).toBeVisible();
    expect(screen.getByRole("tab", { name: "Included 2" })).toBeVisible();
    expect(
      screen.queryByRole("button", {
        name: "Configure reasoning capabilities for unselected",
      }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Select model" }));
    expect(screen.getByRole("option", { name: "first" })).toBeVisible();
    expect(screen.getByRole("option", { name: "second" })).toBeVisible();
    expect(
      screen.queryByRole("option", { name: "unselected" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("option", { name: "first" }));
    await waitForReasoningResolution();
  });

  it("repairs the default when bulk inclusion changes exclude it", async () => {
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [{ model: "first" }, { model: "second", enabled: false }],
      { defaultModel: "first" },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("checkbox", { name: "Select first" }));
    fireEvent.click(screen.getByRole("button", { name: "Exclude selected" }));
    await waitFor(() => {
      expect(latestCatalog().map((row) => row.enabled)).toEqual([false, false]);
      expect(latestDefaultModel()).toBe("");
    });

    fireEvent.click(screen.getByRole("checkbox", { name: "Select second" }));
    await waitFor(() => expect(screen.getByText("1 selected")).toBeVisible());
    fireEvent.click(screen.getByRole("button", { name: "Use only selected" }));
    await waitFor(() => {
      expect(latestCatalog().map((row) => row.enabled !== false)).toEqual([
        false,
        true,
      ]);
      expect(latestDefaultModel()).toBe("second");
    });
    await waitForReasoningResolution();
  });

  it("repairs the default when a single catalog row is excluded", async () => {
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [{ model: "first" }, { model: "second" }],
      { defaultModel: "first" },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("switch", { name: "Include first" }));
    await waitFor(() => {
      expect(latestCatalog().map((row) => row.enabled !== false)).toEqual([
        false,
        true,
      ]);
      expect(latestDefaultModel()).toBe("second");
    });
    await waitForReasoningResolution();
  });

  it("repairs the default and protocol overrides after bulk removal", async () => {
    const user = userEvent.setup();
    const { latestCatalog, latestDefaultModel, latestProtocolOverrides } =
      renderCatalogHarness([{ model: "first" }, { model: "second" }], {
        defaultModel: "first",
        protocolOverrides: { first: "openai_chat" },
      });
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("checkbox", { name: "Select first" }));
    await user.click(screen.getByRole("button", { name: "Catalogue actions" }));
    await user.click(
      screen.getByRole("menuitem", { name: "Remove selected models" }),
    );
    await waitFor(() => {
      expect(latestCatalog().map((row) => row.model)).toEqual(["second"]);
      expect(latestDefaultModel()).toBe("second");
      expect(latestProtocolOverrides()).toEqual({});
    });
    await waitForReasoningResolution();
  });

  it("keeps excluded inventory when pruning outdated included versions", async () => {
    const { latestCatalog } = renderCatalogHarness([
      { model: "gpt-4" },
      { model: "gpt-5" },
      { model: "gpt-3", enabled: false },
    ]);
    await waitForReasoningResolution();

    fireEvent.click(
      screen.getByRole("button", { name: "Keep latest versions" }),
    );
    await waitFor(() => {
      expect(latestCatalog().map((row) => row.model)).toEqual([
        "gpt-5",
        "gpt-3",
      ]);
      expect(latestCatalog()[1].enabled).toBe(false);
    });
    await waitForReasoningResolution();
  });

  it("reveals newly added models even when capability, inclusion, and search filters hide the inventory", async () => {
    renderCatalogHarness(
      Array.from({ length: 21 }, (_, index) => ({
        model: `model-${index}`,
        enabled: false,
        inputModalities: ["text"],
      })),
    );
    fireEvent.change(screen.getByRole("searchbox"), {
      target: { value: "no-match" },
    });
    fireEvent.change(screen.getByRole("combobox", { name: "Input" }), {
      target: { value: "text_only" },
    });
    fireEvent.change(screen.getByRole("combobox", { name: "Sort" }), {
      target: { value: "name" },
    });
    fireEvent.click(screen.getByRole("tab", { name: "Included 0" }));
    fireEvent.click(screen.getByRole("button", { name: "Add model" }));
    expect(screen.getByRole("searchbox")).toHaveValue("");
    expect(screen.getByRole("combobox", { name: "Input" })).toHaveValue("all");
    expect(screen.getByRole("combobox", { name: "Sort" })).toHaveValue("order");
    expect(screen.getByRole("tab", { name: "All 22" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(screen.getByLabelText("Candidate model name")).toBeVisible();
    expect(screen.getByRole("button", { name: "Next models" })).toBeDisabled();
    await waitForReasoningResolution();
  });

  it("searches preserved identity metadata and reacts to incoming alias changes", async () => {
    const metadata: CodexCatalogModel = {
      model: "visible-model",
      canonical_slug: "vendor/canonical",
      slug: "stable-slug",
      aliases: { quick: "upstream-target" },
      name: "Friendly Model",
      enabled: false,
    };
    const { latestCatalog, updateCatalog } = renderCatalogHarness([
      metadata,
      { model: "other-model" },
    ]);
    const search = screen.getByRole("searchbox", { name: "Search models" });
    for (const query of [
      "VENDOR/CANONICAL",
      "stable-slug",
      "quick",
      "upstream-target",
      "friendly",
    ]) {
      fireEvent.change(search, { target: { value: query } });
      expect(
        screen.getByLabelText("Include visible-model"),
      ).toBeInTheDocument();
      expect(
        screen.queryByLabelText("Include other-model"),
      ).not.toBeInTheDocument();
    }
    fireEvent.click(screen.getByRole("checkbox", { name: "Select matching" }));
    fireEvent.click(screen.getByRole("button", { name: "Include selected" }));
    await waitFor(() =>
      expect(latestCatalog()[0]).toMatchObject({
        canonicalSlug: "vendor/canonical",
        slug: "stable-slug",
        aliases: { quick: "upstream-target" },
        name: "Friendly Model",
        enabled: true,
      }),
    );
    await act(async () => {
      updateCatalog([
        { ...latestCatalog()[0], aliases: ["new-alias"] },
        latestCatalog()[1],
      ]);
    });
    expect(latestCatalog()[0].aliases).toEqual(["new-alias"]);
    fireEvent.change(search, { target: { value: "quick" } });
    expect(screen.getByText("No matching models")).toBeInTheDocument();
    fireEvent.change(search, { target: { value: "new-alias" } });
    expect(screen.getByLabelText("Include visible-model")).toBeInTheDocument();
    await waitForReasoningResolution();
  });

  it.each([2, 128])(
    "applies an external catalog of %i rows without serializing it for change detection",
    (rowCount) => {
      const models = Array.from({ length: rowCount }, (_, index) => ({
        model: `snapshot-model-${index}`,
        baseInstructions: "i".repeat(1024),
        enabled: false,
      }));
      const stringify = vi.spyOn(JSON, "stringify");
      let catalogSerializations: number;
      try {
        const { updateCatalog } = renderCatalogHarness(models);
        updateCatalog(models.map((row) => ({ ...row })));
        const replacement = "snapshot-model-new";
        updateCatalog([
          { ...models[0], model: replacement },
          ...models.slice(1),
        ]);
        expect(screen.getByLabelText(`Include ${replacement}`)).toBeVisible();
        expect(screen.queryByLabelText("Include snapshot-model-0")).toBeNull();
        catalogSerializations = stringify.mock.calls.filter(([value]) => {
          const rows = Array.isArray(value)
            ? value
            : (value?.catalog ?? value?.settings?.modelCatalog?.models);
          return (
            Array.isArray(rows) &&
            rows.some((row) => row?.model?.startsWith?.("snapshot-model-"))
          );
        }).length;
      } finally {
        stringify.mockRestore();
      }
      expect(catalogSerializations).toBe(0);
    },
  );

  it.each([2, 128])(
    "uses one reasoning request for the visible models of a %i-row draft",
    async (rowCount) => {
      const models = Array.from({ length: rowCount }, (_, index) => ({
        model: `draft-model-${index}`,
        baseInstructions: "draft instruction ".repeat(64),
      }));
      renderCatalogHarness(models);

      await waitFor(() =>
        expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledTimes(1),
      );
      await waitForReasoningResolution();
      expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledTimes(1);
      expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledWith(
        expect.objectContaining({
          modelCatalog: {
            models: models.map((model) => expect.objectContaining(model)),
          },
        }),
        expect.any(String),
        expect.arrayContaining(["draft-model-0", "draft-model-1"]),
      );
      expect(reasoningApiMocks.resolveSingle).not.toHaveBeenCalled();
    },
  );

  it("keeps successful reasoning results when an individual model has no result", async () => {
    reasoningApiMocks.resolveBatch.mockResolvedValue([
      createSupportedReasoningResolution("working-model", ["high"], "high"),
    ]);
    renderCatalogHarness([
      { model: "unavailable-model" },
      { model: "working-model" },
    ]);
    expect(await screen.findByText("Codex levels: high")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for unavailable-model",
      }),
    );
    expect(
      screen.getByText("Unknown (using server default)"),
    ).toBeInTheDocument();
    expect(reasoningApiMocks.resolveSingle).not.toHaveBeenCalled();
  });

  it("skips superseded draft requests while the previous batch is active", async () => {
    const initial = deferred<CodexModelReasoningResolution[]>();
    const latest = deferred<CodexModelReasoningResolution[]>();
    reasoningApiMocks.resolveBatch
      .mockReturnValueOnce(initial.promise)
      .mockReturnValueOnce(latest.promise);
    const { updateIdentity } = renderReadinessIdentityHarness({
      catalog: [{ model: "changing-model" }],
    });
    await waitFor(() =>
      expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledTimes(1),
    );

    updateIdentity({ baseUrl: "https://intermediate.example/v1" });
    updateIdentity({ baseUrl: "https://latest.example/v1" });
    expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledTimes(1);
    await act(async () =>
      initial.resolve([
        createSupportedReasoningResolution("changing-model", ["low"], "low"),
      ]),
    );

    expect(reasoningApiMocks.resolveBatch).toHaveBeenCalledTimes(2);
    expect(reasoningApiMocks.resolveBatch).toHaveBeenLastCalledWith(
      expect.objectContaining({ base_url: "https://latest.example/v1" }),
      expect.any(String),
      ["changing-model"],
    );
    expect(screen.queryByText("Codex levels: low")).not.toBeInTheDocument();
    await act(async () =>
      latest.resolve([
        createSupportedReasoningResolution("changing-model", ["high"], "high"),
      ]),
    );
    expect(screen.getByText("Codex levels: high")).toBeInTheDocument();
  });

  it("keeps external catalogue loads editable after capability hydration", async () => {
    const { latestCatalog, updateCatalog } = renderCatalogHarness(
      [{ model: "old-model" }],
      {
        presetCatalogModels: [
          { model: "new-model", inputModalities: ["text", "image"] },
        ],
      },
    );
    await waitForReasoningResolution();
    updateCatalog([
      { model: "new-model", aliases: ["new-alias"], enabled: false },
    ]);
    expect(screen.getByLabelText("Candidate model name")).toHaveValue(
      "new-model",
    );
    fireEvent.click(screen.getByLabelText("Include new-model"));
    fireEvent.change(screen.getByLabelText("Menu display name"), {
      target: { value: "New Display Name" },
    });
    await waitFor(() =>
      expect(latestCatalog()[0]).toMatchObject({
        model: "new-model",
        aliases: ["new-alias"],
        enabled: true,
        displayName: "New Display Name",
        inputModalities: ["text", "image"],
        supportsImage: true,
        textOnly: false,
      }),
    );
    await waitForReasoningResolution();
  });

  it("removes staged models hidden by filters and clears stale selection after external loads", async () => {
    const user = userEvent.setup();
    const { latestCatalog, updateCatalog } = renderCatalogHarness([
      { model: "first", enabled: false },
      { model: "second" },
      { model: "retained", aliases: ["keep-alias"] },
    ]);
    await waitForReasoningResolution();
    const search = screen.getByRole("searchbox");
    fireEvent.click(screen.getByRole("checkbox", { name: "Select first" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select second" }));
    fireEvent.change(search, { target: { value: "keep-alias" } });
    await user.click(screen.getByRole("button", { name: "Catalogue actions" }));
    await user.click(
      screen.getByRole("menuitem", { name: "Remove selected models" }),
    );
    expect(latestCatalog().map((row) => row.model)).toEqual(["retained"]);
    expect(latestCatalog()[0].aliases).toEqual(["keep-alias"]);
    expect(screen.getByText("0 selected")).toBeVisible();
    fireEvent.click(screen.getByRole("checkbox", { name: "Select retained" }));
    expect(screen.getByText("1 selected")).toBeVisible();
    await act(async () => {
      updateCatalog([{ model: "replacement" }]);
    });
    expect(screen.getByText("0 selected")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Use only selected" }),
    ).toBeDisabled();
    expect(
      screen.queryByRole("menuitem", { name: "Use only selected" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    expect(
      screen.getByRole("checkbox", { name: "Select replacement" }),
    ).not.toBeChecked();
    await waitForReasoningResolution();
  });

  it("prunes outdated versions across filters without changing retained membership or metadata", async () => {
    const user = userEvent.setup();
    const { latestCatalog } = renderCatalogHarness([
      { model: "vendor/gpt-6-sol", upstreamModel: "vendor/gpt-6-sol" },
      {
        model: "vendor/gpt-6.1-sol",
        enabled: false,
        aliases: ["newest"],
        inputModalities: ["text", "image"],
      },
      { model: "vendor/gpt-6-astra", enabled: true },
      { model: "custom-alias", enabled: false },
    ]);
    await waitForReasoningResolution();
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "Select vendor/gpt-6-sol",
      }),
    );
    fireEvent.change(screen.getByRole("searchbox"), {
      target: { value: "custom-alias" },
    });
    await user.click(
      screen.getByRole("button", { name: "Keep latest versions" }),
    );
    expect(latestCatalog().map((row) => row.model)).toEqual([
      "vendor/gpt-6.1-sol",
      "vendor/gpt-6-astra",
      "custom-alias",
    ]);
    expect(latestCatalog()[0]).toMatchObject({
      enabled: false,
      aliases: ["newest"],
      inputModalities: ["text", "image"],
    });
    expect(screen.getByText("0 selected")).toBeVisible();
    expect(screen.getByRole("tab", { name: "Included 1" })).toBeVisible();
    expect(screen.getByRole("tab", { name: "Excluded 2" })).toBeVisible();
    await user.click(
      screen.getByRole("button", { name: "Keep latest versions" }),
    );
    expect(latestCatalog()).toHaveLength(3);
    await waitForReasoningResolution();
  });

  it("persists searched inclusion changes and exposes only included rows to default and reasoning pickers", async () => {
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [
        { model: "hidden", upstreamModel: "wire-hidden", enabled: false },
        { model: "kept", upstreamModel: "wire-kept" },
      ],
      { defaultModel: "" },
    );
    await waitForReasoningResolution();
    expect(
      screen.queryByRole("button", {
        name: "Configure reasoning capabilities for hidden",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for kept",
      }),
    ).toBeVisible();
    expect(
      reasoningApiMocks.resolve.mock.calls.every(
        ([settings, , model]) =>
          model === "kept" &&
          settings.modelCatalog.models.every(
            (row: CodexCatalogModel) => row.enabled !== false,
          ),
      ),
    ).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Select model" }));
    expect(screen.getByRole("option", { name: "kept" })).toBeVisible();
    expect(
      screen.queryByRole("option", { name: "hidden" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("option", { name: "kept" }));
    expect(latestDefaultModel()).toBe("kept");

    fireEvent.change(screen.getByRole("searchbox", { name: "Search models" }), {
      target: { value: "WIRE-HIDDEN" },
    });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select matching" }));
    fireEvent.click(screen.getByRole("button", { name: "Include selected" }));
    await waitFor(() => expect(latestCatalog()[0].enabled).toBe(true));
    expect(latestCatalog()[1].model).toBe("kept");
    expect(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for hidden",
      }),
    ).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Select model" }));
    expect(screen.getByRole("option", { name: "hidden" })).toBeVisible();
    fireEvent.click(screen.getByRole("option", { name: "hidden" }));
    expect(latestDefaultModel()).toBe("hidden");
    fireEvent.click(screen.getByRole("checkbox", { name: "Select matching" }));
    fireEvent.click(screen.getByRole("button", { name: "Exclude selected" }));
    await waitFor(() => expect(latestCatalog()[0].enabled).toBe(false));
    expect(
      screen.queryByRole("button", {
        name: "Configure reasoning capabilities for hidden",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "Included 1" })).toBeVisible();
    await waitForReasoningResolution();
  });

  it("disables omitted models on a complete catalog sync without reviving hidden choices", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "wire-kept", ownedBy: null },
      { id: "hidden", ownedBy: null },
      { id: "new", ownedBy: null },
    ]);
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [
        { model: "kept", upstreamModel: "wire-kept", displayName: "My Model" },
        { model: "removed" },
        { model: "hidden", enabled: false },
      ],
      { defaultModel: "removed" },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "kept",
          upstreamModel: "wire-kept",
          displayName: "My Model",
        }),
        expect.objectContaining({ model: "removed", enabled: false }),
        expect.objectContaining({ model: "hidden", enabled: false }),
        expect.objectContaining({ model: "new", enabled: false }),
      ]);
    });
    expect(latestCatalog()[0].enabled).not.toBe(false);
    expect(latestDefaultModel()).toBe("kept");
    expect(
      screen.queryByRole("button", {
        name: "Configure reasoning capabilities for removed",
      }),
    ).not.toBeInTheDocument();
    await waitForReasoningResolution();
  });

  it("preserves catalog inclusion when the provider returns an empty list", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([]);
    const { latestCatalog } = renderCatalogHarness([{ model: "removed" }]);
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    const review = await screen.findByRole("dialog", {
      name: "Review model sync",
    });
    expect(
      within(review).queryByRole("button", { name: "Apply to draft" }),
    ).not.toBeInTheDocument();
    fireEvent.click(within(review).getByRole("button", { name: "Close" }));
    expect(latestCatalog()).toEqual([{ model: "removed" }]);
    expect(screen.queryByText("No included models")).not.toBeInTheDocument();
    await waitForReasoningResolution();
  });

  it("preserves catalog inclusion after a failed sync", async () => {
    vi.mocked(fetchModelsForConfig).mockRejectedValueOnce(new Error("offline"));
    const { latestCatalog } = renderCatalogHarness([{ model: "kept" }]);
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    expect(
      screen.queryByRole("dialog", { name: "Review model sync" }),
    ).not.toBeInTheDocument();
    expect(latestCatalog()).toEqual([{ model: "kept" }]);
    await waitForReasoningResolution();
  });

  it("preserves independent key-group inventory on a primary-key sync", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "primary", ownedBy: null },
      { id: "fresh", ownedBy: null },
    ]);
    const { latestCatalog } = renderCatalogHarness(
      [{ model: "primary" }, { model: "other-key-model" }],
      {
        apiKeyGroups: [
          { id: "other", apiKeys: ["other-key"], models: ["other-key-model"] },
        ],
      },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    const review = await screen.findByRole("dialog", {
      name: "Review model sync",
    });
    expect(
      within(review).queryByRole("radio", { name: "Disable missing models" }),
    ).not.toBeInTheDocument();
    expect(
      within(review).queryByRole("radio", { name: "Replace catalog" }),
    ).not.toBeInTheDocument();
    fireEvent.click(
      within(review).getByRole("button", { name: "Apply to draft" }),
    );
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledOnce());
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    expect(latestCatalog()).toEqual([
      expect.objectContaining({ model: "primary" }),
      expect.objectContaining({ model: "other-key-model" }),
      expect.objectContaining({ model: "fresh", enabled: false }),
    ]);
    expect(
      latestCatalog()
        .filter((model) => model.enabled !== false)
        .map((model) => model.model),
    ).toEqual(["primary", "other-key-model"]);
    expect(
      screen.queryByRole("button", { name: /Enable only synced models/ }),
    ).not.toBeInTheDocument();
    await waitForReasoningResolution();
  });

  it("enables discovered inventory only through explicit catalog selection without deleting omitted rows", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "primary", ownedBy: null },
      { id: "fresh", ownedBy: null },
    ]);
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [{ model: "primary" }, { model: "other-key-model" }],
      { defaultModel: "other-key-model" },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(latestCatalog()).toHaveLength(3));
    expect(latestCatalog()).toEqual([
      expect.objectContaining({ model: "primary" }),
      expect.objectContaining({ model: "other-key-model", enabled: false }),
      expect.objectContaining({ model: "fresh", enabled: false }),
    ]);
    expect(latestCatalog()[0].enabled).not.toBe(false);
    expect(
      screen.queryByRole("button", {
        name: /Enable only synced models|^Replace catalog/,
      }),
    ).not.toBeInTheDocument();

    // The catalog table can include newly discovered models after review.
    fireEvent.click(screen.getByRole("checkbox", { name: "Select primary" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select fresh" }));
    fireEvent.click(screen.getByRole("button", { name: "Include selected" }));
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({ model: "primary", enabled: true }),
        expect.objectContaining({ model: "other-key-model", enabled: false }),
        expect.objectContaining({ model: "fresh", enabled: true }),
      ]);
    });
    expect(latestDefaultModel()).toBe("primary");
    await waitForReasoningResolution();
  });

  it("enables only models with reasoning efforts from the fixed catalog action bar", async () => {
    const reasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: ["none", "low", "high"],
      defaultEffort: "high",
      disableAllowed: true,
      upstream: { format: "string", parameter: "reasoning_effort" },
      source: "user",
    };
    const noneOnly: NonNullable<CodexCatalogModel["reasoning"]> = {
      supportedEfforts: ["none"],
      disableAllowed: true,
      upstream: { format: "none", parameter: "reasoning" },
      source: "user",
    };
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [
        {
          model: "reasoning-model",
          displayName: "My reasoning model",
          enabled: false,
          reasoning,
        },
        { model: "none-only-model", reasoning: noneOnly },
        { model: "unknown-model" },
      ],
      { defaultModel: "unknown-model" },
    );
    await waitForReasoningResolution();

    const toolbar = screen.getByRole("group", {
      name: "Model selection actions",
    });
    expect(toolbar).toHaveClass("sticky", "bottom-0");
    const action = within(toolbar).getByRole("button", {
      name: "Enable only models with reasoning effort (1)",
    });
    const readiness = screen
      .getByRole("heading", { name: "Models and compatibility" })
      .closest("section");
    expect(readiness).not.toBeNull();
    expect(
      within(readiness!).queryByRole("button", {
        name: /Enable only models with reasoning effort/,
      }),
    ).not.toBeInTheDocument();

    fireEvent.click(action);

    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "reasoning-model",
          displayName: "My reasoning model",
          enabled: true,
          reasoning,
        }),
        expect.objectContaining({ model: "none-only-model", enabled: false }),
        expect.objectContaining({ model: "unknown-model", enabled: false }),
      ]);
    });
    expect(latestDefaultModel()).toBe("reasoning-model");
    expect(within(toolbar).getByText("0 selected")).toBeVisible();
    await waitForReasoningResolution();
  });
  it("refreshes the catalog without replacing curated inclusion, aliases, or default", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "wire-kept", ownedBy: null, contextWindow: 256000 },
      { id: "wire-hidden", ownedBy: null, contextWindow: 512000 },
      { id: "new", ownedBy: null },
    ]);
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness(
      [
        {
          model: "favorite",
          upstreamModel: "wire-kept",
          displayName: "My chosen model",
          aliases: ["my-public-alias"],
          contextWindow: "128000",
          enabled: true,
        },
        {
          model: "hidden-favorite",
          upstreamModel: "wire-hidden",
          displayName: "My excluded model",
          enabled: false,
        },
        { model: "removed", displayName: "Retained old model" },
        {
          model: "manual-only",
          displayName: "Retained custom model",
          enabled: false,
        },
      ],
      { defaultModel: "favorite" },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(latestCatalog()).toHaveLength(5));
    expect(latestCatalog()[0].enabled).toBe(true);
    expect(
      latestCatalog()
        .slice(1)
        .every((row) => row.enabled === false),
    ).toBe(true);

    expect(
      screen.queryByRole("button", {
        name: /Enable only synced models|^Replace catalog/,
      }),
    ).not.toBeInTheDocument();
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "favorite",
          upstreamModel: "wire-kept",
          displayName: "My chosen model",
          aliases: ["my-public-alias"],
          contextWindow: "256000",
          enabled: true,
        }),
        expect.objectContaining({
          model: "hidden-favorite",
          upstreamModel: "wire-hidden",
          displayName: "My excluded model",
          enabled: false,
        }),
        expect.objectContaining({
          model: "removed",
          displayName: "Retained old model",
          enabled: false,
        }),
        expect.objectContaining({
          model: "manual-only",
          displayName: "Retained custom model",
          enabled: false,
        }),
        expect.objectContaining({ model: "new", enabled: false }),
      ]);
    });
    expect(fetchModelsForConfig).toHaveBeenCalledOnce();
    expect(latestDefaultModel()).toBe("favorite");
    await waitForReasoningResolution();
  });

  it("uses current exclusions and edits when an in-flight repeat sync completes", async () => {
    const repeatedSync =
      deferred<Array<{ id: string; ownedBy: null; contextWindow?: number }>>();
    vi.mocked(fetchModelsForConfig)
      .mockResolvedValueOnce([
        { id: "wire-kept", ownedBy: null },
        { id: "new", ownedBy: null },
      ])
      .mockReturnValueOnce(repeatedSync.promise);
    const { latestCatalog, updateCatalog, latestDefaultModel } =
      renderCatalogHarness(
        [
          {
            model: "favorite",
            upstreamModel: "wire-kept",
            aliases: ["keep-this-alias"],
            displayName: "Original label",
            enabled: true,
          },
        ],
        { defaultModel: "" },
      );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(latestCatalog()).toHaveLength(2));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));
    await updateCatalog(
      latestCatalog().map((row) => ({
        ...row,
        ...(row.model === "favorite"
          ? { displayName: "Edited while sync is pending" }
          : {}),
        enabled: false,
      })),
    );
    await waitForReasoningResolution();
    expect(screen.getByText("No included models")).toBeVisible();
    expect(
      screen.queryByRole("button", {
        name: /Enable only synced models|^Replace catalog/,
      }),
    ).not.toBeInTheDocument();

    await act(async () => {
      repeatedSync.resolve([
        { id: "wire-kept", ownedBy: null, contextWindow: 256000 },
        { id: "new", ownedBy: null },
      ]);
      await repeatedSync.promise;
    });
    await applyModelSyncReview();
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "favorite",
          upstreamModel: "wire-kept",
          aliases: ["keep-this-alias"],
          displayName: "Edited while sync is pending",
          contextWindow: "256000",
          enabled: false,
        }),
        expect.objectContaining({ model: "new", enabled: false }),
      ]);
    });
    expect(latestDefaultModel()).toBe("");
    expect(screen.getByText("No included models")).toBeVisible();
    await waitForReasoningResolution();
  });

  it("preserves manually included custom and missing models when a later sync fails", async () => {
    vi.mocked(fetchModelsForConfig)
      .mockResolvedValueOnce([
        { id: "wire-kept", ownedBy: null },
        { id: "new", ownedBy: null },
      ])
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce([
        { id: "wire-kept", ownedBy: null },
        { id: "new", ownedBy: null },
      ]);
    const { latestCatalog, updateCatalog, latestDefaultModel } =
      renderCatalogHarness(
        [
          { model: "favorite", upstreamModel: "wire-kept", enabled: true },
          { model: "missing", enabled: true },
        ],
        { defaultModel: "favorite" },
      );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({ model: "favorite", enabled: true }),
        expect.objectContaining({ model: "missing", enabled: false }),
        expect.objectContaining({ model: "new", enabled: false }),
      ]);
    });
    await updateCatalog([
      ...latestCatalog().map((row) =>
        row.model === "missing" ? { ...row, enabled: true } : row,
      ),
      {
        model: "custom-after-sync",
        upstreamModel: "",
        contextWindow: "",
        displayName: "My manually included custom model",
        aliases: ["custom-alias"],
        enabled: true,
      },
    ]);
    await waitForReasoningResolution();
    expect(latestCatalog().filter((row) => row.enabled !== false)).toHaveLength(
      3,
    );
    expect(
      screen.queryByRole("button", {
        name: /Enable only synced models|^Replace catalog/,
      }),
    ).not.toBeInTheDocument();
    const beforeFailure = structuredClone(latestCatalog());
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    expect(latestCatalog()).toEqual(beforeFailure);

    // The default review option disables absent rows and keeps them editable.
    // Restore custom and missing inclusions through the catalog table.
    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(3));
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({ model: "favorite", enabled: true }),
        expect.objectContaining({ model: "missing", enabled: false }),
        expect.objectContaining({ model: "new", enabled: false }),
        expect.objectContaining({
          model: "custom-after-sync",
          displayName: "My manually included custom model",
          aliases: ["custom-alias"],
          enabled: false,
        }),
      ]);
    });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select missing" }));
    fireEvent.click(
      screen.getByRole("checkbox", { name: "Select custom-after-sync" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Include selected" }));
    await waitFor(() => expect(latestCatalog()).toEqual(beforeFailure));
    expect(latestCatalog()).toEqual([
      expect.objectContaining({ model: "favorite", enabled: true }),
      expect.objectContaining({ model: "missing", enabled: true }),
      expect.objectContaining({ model: "new", enabled: false }),
      expect.objectContaining({
        model: "custom-after-sync",
        displayName: "My manually included custom model",
        aliases: ["custom-alias"],
        enabled: true,
      }),
    ]);
    expect(latestDefaultModel()).toBe("favorite");
    await waitForReasoningResolution();
  });

  it("enables the initial inventory and reviews repeat syncs", async () => {
    vi.mocked(fetchModelsForConfig)
      .mockResolvedValueOnce([{ id: "new", ownedBy: null }])
      .mockResolvedValueOnce([
        { id: "new", ownedBy: null, contextWindow: 256000 },
      ]);
    const { latestCatalog, latestDefaultModel } = renderCatalogHarness([], {
      defaultModel: "",
    });
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await waitFor(() => expect(latestCatalog()).toHaveLength(1));
    expect(
      screen.queryByRole("dialog", { name: "Review model sync" }),
    ).not.toBeInTheDocument();
    expect(latestCatalog()[0].enabled).toBe(true);
    expect(
      screen.queryByRole("button", {
        name: /Enable only synced models|^Replace catalog/,
      }),
    ).not.toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Sync models" })).toBeEnabled(),
    );
    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(fetchModelsForConfig).toHaveBeenCalledTimes(2));
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "new",
          contextWindow: "256000",
          enabled: true,
        }),
      ]);
    });
    expect(latestDefaultModel()).toBe("new");
    expect(screen.queryByText("No included models")).not.toBeInTheDocument();
    await waitForReasoningResolution();
  });

  it("does not fall back to fetched models when every catalogue row is excluded", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "hidden", ownedBy: null, contextWindow: 128000 },
      { id: "new-model", ownedBy: null },
    ]);
    const { latestCatalog, container } = renderCatalogHarness(
      [{ model: "hidden", enabled: false }],
      { defaultModel: "", shouldShowSpeedTest: true },
    );
    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();
    await waitFor(() => expect(latestCatalog()).toHaveLength(2));
    expect(latestCatalog().every((model) => model.enabled === false)).toBe(
      true,
    );
    expect(screen.getByText("No included models")).toBeVisible();
    const defaultModelField =
      container.querySelector("#codexDefaultModel")!.parentElement!;
    expect(
      within(defaultModelField).queryByRole("button", {
        name: "Select model",
      }),
    ).not.toBeInTheDocument();
    expect(reasoningApiMocks.resolve).not.toHaveBeenCalled();
    fireEvent.change(screen.getByRole("searchbox", { name: "Search models" }), {
      target: { value: "hidden" },
    });
    fireEvent.click(screen.getByRole("checkbox", { name: "Select matching" }));
    fireEvent.click(screen.getByRole("button", { name: "Include selected" }));
    await waitFor(() => expect(latestCatalog()[0].enabled).toBe(true));
    expect(latestCatalog()[1].enabled).toBe(false);
    fireEvent.click(
      within(defaultModelField).getByRole("button", { name: "Select model" }),
    );
    expect(screen.getByRole("option", { name: "hidden" })).toBeVisible();
    expect(
      screen.queryByRole("option", { name: "new-model" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("option", { name: "hidden" }));
    await waitForReasoningResolution();
  });
  it("restores split persistence and per-model transports from the editor snapshot", async () => {
    const responsesRecord = createDeepProbeRecord(
      "gpt-5.5",
      "open_ai_responses",
    );
    const chatRecord = createDeepProbeRecord("qwen3.8", "open_ai_chat");
    const logicalProvider = {
      id: "codex-thirdparty",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5" }, { model: "qwen3.8" }],
        },
      },
    };
    renderCatalogHarness([{ model: "gpt-5.5" }, { model: "qwen3.8" }], {
      openAdvancedOptions: false,
      codexProviderEditorSnapshot: {
        logicalProvider,
        adaptation: {
          persistence: "split",
          status: "ready",
          effectiveTransport: "mixed",
          testedAt: 1_777_777_777,
          expiresAt: 1_888_888_888,
          models: [
            {
              publicModel: "gpt-5.5",
              upstreamModel: "gpt-5.5",
              choice: "follow_auto",
              choiceSource: "automatic",
              effectiveTransport: "open_ai_responses",
              readiness: "verified",
              responses: responsesRecord,
              chat: null,
            },
            {
              publicModel: "qwen3.8",
              upstreamModel: "qwen3.8",
              choice: "openai_chat",
              choiceSource: "manual",
              effectiveTransport: "open_ai_chat",
              readiness: "verified",
              responses: null,
              chat: chatRecord,
            },
          ],
        },
      },
    });
    await waitForReasoningResolution();

    expect(
      screen.getByText("Automatic adaptation · Responses + Chat"),
    ).toBeInTheDocument();
    expect(screen.getByText(/gpt-5\.5:\s*Responses/)).toBeInTheDocument();
    expect(screen.getByText(/qwen3\.8:\s*Chat/)).toBeInTheDocument();
    expect(screen.getByText(/Evidence time/)).toBeInTheDocument();
    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "View saved probe details" }),
    );
    expect(
      await screen.findByRole("heading", {
        name: "Codex deep compatibility probe",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getAllByText("View field mappings and runtime behavior"),
    ).toHaveLength(4);
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it("stores an advanced per-model protocol choice outside modelCatalog", async () => {
    const { latestCatalog, latestProtocolOverrides } = renderCatalogHarness(
      [{ model: "qwen3.8", upstreamModel: "Qwen/Qwen3.8" }],
      {
        protocolOverrides: { "qwen3.8": "openai_chat" },
      },
    );

    fireEvent.change(screen.getByLabelText("qwen3.8 protocol selection"), {
      target: { value: "openai_responses" },
    });

    await waitFor(() => {
      expect(latestProtocolOverrides()).toEqual({
        "qwen3.8": "openai_responses",
      });
    });
    expect(latestCatalog()[0]).not.toHaveProperty("apiFormat");
  });

  it("moves a per-model protocol override when the public model is renamed", async () => {
    const { latestProtocolOverrides } = renderCatalogHarness(
      [{ model: "qwen3.8", upstreamModel: "Qwen/Qwen3.8" }],
      {
        protocolOverrides: { "qwen3.8": "openai_chat" },
      },
    );

    fireEvent.change(screen.getByLabelText("Candidate model name"), {
      target: { value: "qwen3.8-coder" },
    });

    await waitFor(() => {
      expect(latestProtocolOverrides()).toEqual({
        "qwen3.8-coder": "openai_chat",
      });
    });
  });

  it("surfaces a persisted legacy mixed-protocol catalog as migration-required", async () => {
    renderCatalogHarness(
      [
        { model: "qwen-chat", apiFormat: "openai_chat" },
        { model: "qwen-responses", apiFormat: "openai_responses" },
      ],
      { openAdvancedOptions: false },
    );
    await waitForReasoningResolution();

    expect(
      screen.getByText(
        "Legacy mixed-protocol configuration; revalidation and migration required",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/reruns the dual-protocol deep probe/),
    ).toBeInTheDocument();
  });

  it("keeps the model catalog in normal settings before model reasoning", async () => {
    renderCatalogHarness([{ model: "qwen3.8" }], {
      openAdvancedOptions: false,
    });
    await waitForReasoningResolution();

    expect(screen.getByText("Model catalog details")).toBeInTheDocument();
    expect(
      screen.getByRole("heading", { name: "Model reasoning capabilities" }),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for qwen3.8",
      }),
    );
    expect(
      screen.getByLabelText("qwen3.8 reasoning capability source"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Codex reasoning capability \(/),
    ).not.toBeInTheDocument();
    expect(
      screen
        .getByText("Model catalog details")
        .compareDocumentPosition(
          screen.getByRole("heading", { name: "Model reasoning capabilities" }),
        ) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("lets users override and restore a preset model's input capability", async () => {
    const preset: CodexCatalogModel = {
      model: "deepseek-v4-flash-vision-exp",
      inputModalities: ["text", "image"],
      supportsImage: true,
      textOnly: false,
    };
    const { latestCatalog } = renderCatalogHarness([preset], {
      presetCatalogModels: [preset],
    });

    expect(
      screen.getByRole("button", {
        name: "deepseek-v4-flash-vision-exp Text and image",
      }),
    ).toHaveAttribute("aria-pressed", "true");

    fireEvent.click(
      screen.getByRole("button", {
        name: "deepseek-v4-flash-vision-exp Text only",
      }),
    );
    await waitFor(() => {
      expect(latestCatalog()[0]).toEqual(
        expect.objectContaining({
          inputModalities: ["text"],
          supportsImage: false,
          textOnly: true,
        }),
      );
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "deepseek-v4-flash-vision-exp restore CCSM input capability preset",
      }),
    );
    await waitFor(() => {
      expect(latestCatalog()[0]).toEqual(
        expect.objectContaining({
          inputModalities: ["text", "image"],
          supportsImage: true,
          textOnly: false,
        }),
      );
    });
  });

  it("resolves distinct public catalog rows instead of borrowing their shared upstream sibling's reasoning and Ultra", async () => {
    const models: CodexCatalogModel[] = [
      { model: "shared-wire" },
      {
        model: "public-a",
        upstreamModel: "shared-wire",
        codexUltra: { enabled: true, providerEffort: "max" },
      },
      { model: "public-b", upstreamModel: "shared-wire" },
      {
        model: "excluded-public",
        upstreamModel: "shared-wire",
        enabled: false,
      },
    ];
    const snapshot = JSON.stringify(models);
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) =>
        model === "public-a"
          ? createSupportedReasoningResolution(
              model,
              ["high", "max"],
              "max",
              true,
            )
          : model === "public-b"
            ? createSupportedReasoningResolution(model, ["medium"], "medium")
            : createSupportedReasoningResolution(model, ["low"], "low"),
    );
    const { latestCatalog } = renderCatalogHarness(models);
    const summaryFor = (model: string) =>
      within(
        screen
          .getByRole("button", {
            name: `Configure reasoning capabilities for ${model}`,
          })
          .closest("article")!,
      );
    await waitFor(() =>
      expect(
        summaryFor("public-a").getByText("Codex levels: high / max / ultra"),
      ).toBeInTheDocument(),
    );
    expect(
      summaryFor("public-b").getByText("Codex levels: medium"),
    ).toBeInTheDocument();
    expect(
      summaryFor("shared-wire").getByText("Codex levels: low"),
    ).toBeInTheDocument();
    expect(
      summaryFor("public-a").getByText("Default: max"),
    ).toBeInTheDocument();
    expect(
      summaryFor("public-b").getByText("Default: medium"),
    ).toBeInTheDocument();
    expect(
      summaryFor("public-a").getByLabelText("Send Ultra as (public-a)"),
    ).toHaveValue("max");
    expect(
      within(summaryFor("public-a").getByLabelText("Send Ultra as (public-a)"))
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["", "high", "max"]);
    expect(
      reasoningApiMocks.resolve.mock.calls.map(([, , model]) => model),
    ).toEqual(expect.arrayContaining(["shared-wire", "public-a", "public-b"]));
    expect(
      reasoningApiMocks.resolve.mock.calls.some(
        ([, , model]) => model === "excluded-public",
      ),
    ).toBe(false);
    expect(latestCatalog()).toEqual(models);
    expect(JSON.stringify(models)).toBe(snapshot);
  });

  it("detects the wire model but resolves the canonical public row after detection", async () => {
    let redetected = false;
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) =>
        redetected
          ? createSupportedReasoningResolution(
              model,
              model === "public-a" ? ["high", "max"] : ["low"],
              model === "public-a" ? "max" : "low",
              model === "public-a",
            )
          : createUnknownReasoningResolution(model),
    );
    reasoningApiMocks.trigger.mockImplementation(async () => {
      redetected = true;
      return createDetectedReasoningOutcome("shared-wire");
    });
    const { latestCatalog, onCatalogChange } = renderCatalogHarness([
      { model: "public-a", upstreamModel: "shared-wire" },
    ]);
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for public-a",
      }),
    );
    await screen.findByRole("button", { name: "Detect again" });
    fireEvent.click(screen.getByRole("button", { name: "Detect again" }));
    await waitFor(() =>
      expect(
        screen.getByText("Codex levels: high / max / ultra"),
      ).toBeInTheDocument(),
    );
    expect(reasoningApiMocks.trigger).toHaveBeenCalledWith(
      expect.objectContaining({ id: "codex-thirdparty" }),
      "shared-wire",
    );
    expect(reasoningApiMocks.resolve).toHaveBeenLastCalledWith(
      expect.objectContaining({
        modelCatalog: expect.objectContaining({
          models: expect.arrayContaining([
            expect.objectContaining({
              model: "public-a",
              upstreamModel: "shared-wire",
            }),
          ]),
        }),
      }),
      "codex-thirdparty",
      "public-a",
    );
    expect(onCatalogChange).not.toHaveBeenCalled();
    expect(latestCatalog()).toEqual([
      { model: "public-a", upstreamModel: "shared-wire" },
    ]);
  });

  it("does not let an old provider reasoning detection overwrite the refreshed current source", async () => {
    const oldDetection = deferred<CodexReasoningDiscoveryOutcome>();
    reasoningApiMocks.trigger.mockReturnValue(oldDetection.promise);
    reasoningApiMocks.resolve.mockImplementation(
      async (settings, _provider, model) =>
        settings.base_url === "https://current.example/v1"
          ? createSupportedReasoningResolution(
              model,
              ["high", "max"],
              "max",
              true,
            )
          : createUnknownReasoningResolution(model),
    );
    const { updateIdentity } = renderReadinessIdentityHarness({
      catalog: [{ model: "public-a", upstreamModel: "shared-wire" }],
    });
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for public-a",
      }),
    );
    await screen.findByRole("button", { name: "Detect again" });
    fireEvent.click(screen.getByRole("button", { name: "Detect again" }));
    await waitFor(() =>
      expect(reasoningApiMocks.trigger).toHaveBeenCalledTimes(1),
    );
    updateIdentity({ baseUrl: "https://current.example/v1" });
    await screen.findByText("Codex levels: high / max / ultra");
    const currentCalls = reasoningApiMocks.resolve.mock.calls.length;
    await act(async () =>
      oldDetection.resolve(createDetectedReasoningOutcome("shared-wire")),
    );
    expect(
      screen.getByText("Codex levels: high / max / ultra"),
    ).toBeInTheDocument();
    expect(reasoningApiMocks.resolve).toHaveBeenCalledTimes(currentCalls);
  });

  it("hides stale reasoning actions while the current provider capability request is pending", async () => {
    const currentResolution = deferred<CodexModelReasoningResolution>();
    reasoningApiMocks.resolve.mockImplementation(
      async (settings, _provider, model) =>
        settings.base_url === "https://current.example/v1"
          ? currentResolution.promise
          : createSupportedReasoningResolution(
              model,
              ["high", "max"],
              "max",
              true,
            ),
    );
    const { updateIdentity } = renderReadinessIdentityHarness({
      catalog: [{ model: "public-a", upstreamModel: "shared-wire" }],
    });
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for public-a",
      }),
    );
    await screen.findByRole("button", {
      name: "Customize from current result",
    });
    expect(
      screen.getByText("Codex levels: high / max / ultra"),
    ).toBeInTheDocument();
    updateIdentity({ baseUrl: "https://current.example/v1" });
    expect(
      screen.queryByRole("button", { name: "Customize from current result" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Codex levels: high / max / ultra"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(
        "Reading the unified reasoning capability result for this model…",
      ),
    ).toBeInTheDocument();
    await act(async () =>
      currentResolution.resolve(
        createSupportedReasoningResolution("public-a", ["low"], "low"),
      ),
    );
    expect(screen.getByText("Codex levels: low")).toBeInTheDocument();
  });

  it("re-evaluates the active TOML transport for reasoning edits, resolve and detection", async () => {
    const configFor = (selected: "sublyx" | "openrouter") =>
      `model_provider = "${selected}"\n` +
      '[model_providers.sublyx]\nname = "Sublyx"\nbase_url = "https://api.sublyx.example/v1"\n' +
      '[model_providers.openrouter]\nname = "OpenRouter"\nbase_url = "https://openrouter.ai/api/v1"\n';
    const sublyxConfig = configFor("sublyx");
    const openrouterConfig = configFor("openrouter");
    const model = "gpt-shared";
    const staleCapability: NonNullable<CodexCatalogModel["reasoning"]> = {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: ["low", "xhigh", "max"],
      defaultEffort: "max",
      disableAllowed: false,
      upstream: {
        format: "reasoning_object",
        parameter: "reasoning.effort",
        effortMap: { low: "low", xhigh: "xhigh", max: "max" },
      },
      source: "user",
      providerKey: "sublyx",
    };
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, requestedModel) =>
        createUnknownReasoningResolution(requestedModel),
    );
    reasoningApiMocks.trigger.mockResolvedValue(
      createDetectedReasoningOutcome(model),
    );
    const { updateConfig, latestCatalog } = renderCatalogHarness(
      [{ model, reasoning: staleCapability }],
      {
        baseUrl: "",
        providerName: "Sublyx legacy label",
        codexConfig: sublyxConfig,
      },
    );
    fireEvent.click(
      screen.getByRole("button", {
        name: `Configure reasoning capabilities for ${model}`,
      }),
    );
    await screen.findByRole("button", { name: "Detect again" });
    expect(
      screen.getByLabelText("Provider-native effort max"),
    ).toBeInTheDocument();
    expect(reasoningApiMocks.resolve).toHaveBeenLastCalledWith(
      expect.objectContaining({
        providerName: "Sublyx legacy label",
        base_url: "",
        config: sublyxConfig,
      }),
      "codex-thirdparty",
      model,
    );
    fireEvent.click(screen.getByRole("button", { name: "Detect again" }));
    await waitFor(() =>
      expect(reasoningApiMocks.trigger).toHaveBeenLastCalledWith(
        {
          id: "codex-thirdparty",
          name: "Sublyx legacy label",
          category: "custom",
          settingsConfig: { base_url: "", config: sublyxConfig },
        },
        model,
      ),
    );

    updateConfig(openrouterConfig);
    await waitFor(() =>
      expect(reasoningApiMocks.resolve).toHaveBeenLastCalledWith(
        expect.objectContaining({
          providerName: "Sublyx legacy label",
          base_url: "",
          config: openrouterConfig,
        }),
        "codex-thirdparty",
        model,
      ),
    );
    expect(
      await screen.findByLabelText("Provider-native effort max"),
    ).toBeInTheDocument();
    expect(
      screen.getByLabelText(`${model} provider default effort`),
    ).toHaveValue("max");
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Detect again" }),
      ).toBeEnabled(),
    );
    fireEvent.click(screen.getByRole("button", { name: "Detect again" }));
    await waitFor(() =>
      expect(reasoningApiMocks.trigger).toHaveBeenLastCalledWith(
        {
          id: "codex-thirdparty",
          name: "Sublyx legacy label",
          category: "custom",
          settingsConfig: { base_url: "", config: openrouterConfig },
        },
        model,
      ),
    );
    expect(latestCatalog()).toEqual([{ model, reasoning: staleCapability }]);
  });

  it.each([
    ["inherited maintained overlay", undefined, true],
    [
      "explicit native max target",
      { enabled: true, providerEffort: "max" as const },
      true,
    ],
    [
      "explicit disabled override",
      { enabled: false, providerEffort: "max" as const },
      false,
    ],
  ] as const)(
    "displays effective Ultra state for %s",
    async (_case, codexUltra, enabled) => {
      // An explicit native Max target is valid for this maintained/audited
      // model; an unknown GPT slug must not inherit that capability.
      const model = "gpt-6.1-sol";
      reasoningApiMocks.resolve.mockImplementation(
        async (_settings, _provider, requestedModel) => {
          const resolution = createSupportedReasoningResolution(
            requestedModel,
            ["low", "xhigh", "max"],
            "xhigh",
            true,
          );
          return {
            ...resolution,
            source: "library",
            resolved: {
              ...resolution.resolved,
              confidence: "maintained",
              effortMap: {
                low: "low",
                xhigh: "xhigh",
                max: "max",
                ultra: "xhigh",
              },
            },
          };
        },
      );
      const row: CodexCatalogModel = {
        model,
        ...(codexUltra ? { codexUltra } : {}),
      };
      const { latestCatalog } = renderCatalogHarness([row], {
        baseUrl: "https://api.sublyx.example/v1",
        providerName: "Sublyx",
      });
      const checkbox = screen.getByRole("checkbox", {
        name: `Unlock Ultra for ${model}`,
      });
      const target = screen.getByRole("combobox", {
        name: `Send Ultra as (${model})`,
      });
      const expectedTarget = codexUltra?.providerEffort ?? "xhigh";
      await waitFor(() => expect(target).toHaveValue(expectedTarget));
      if (enabled) {
        expect(checkbox).toBeChecked();
        expect(target).toBeEnabled();
        expect(
          within(target).getByRole("option", { selected: true }),
        ).toHaveTextContent(
          expectedTarget === "max" ? "Max" : "Extra High (xhigh)",
        );
      } else {
        expect(checkbox).not.toBeChecked();
        expect(target).toBeDisabled();
      }
      expect(
        within(target).getByRole("option", { name: "Max" }),
      ).toBeInTheDocument();
      expect(latestCatalog()).toEqual([row]);
    },
  );

  it("writes the selected main agent Ultra target to the model catalog", async () => {
    const model = "gpt-6.2-sol";
    reasoningApiMocks.resolve.mockResolvedValue(
      createSupportedReasoningResolution(
        model,
        ["xhigh", "max"],
        "xhigh",
        true,
      ),
    );
    const { latestCatalog } = renderCatalogHarness(
      [{ model, codexUltra: { enabled: true, providerEffort: "max" } }],
      { baseUrl: "https://api.sublyx.example/v1", providerName: "Sublyx" },
    );
    const target = screen.getByRole("combobox", {
      name: `Send Ultra as (${model})`,
    });
    const user = userEvent.setup();

    expect(screen.getByText("Main agent Ultra")).toBeInTheDocument();
    const xhigh = await within(target).findByRole("option", {
      name: "Extra High (xhigh)",
    });
    const max = within(target).getByRole("option", { name: "Max" });

    await user.selectOptions(target, xhigh);
    expect(latestCatalog()).toHaveLength(1);
    expect(latestCatalog()[0].model).toBe(model);
    expect(latestCatalog()[0].codexUltra).toEqual({
      enabled: true,
      providerEffort: "xhigh",
      providerEffortSource: "user",
    });
    expect(target).toHaveValue("xhigh");

    await user.selectOptions(target, max);
    expect(latestCatalog()[0].codexUltra).toEqual({
      enabled: true,
      providerEffort: "max",
      providerEffortSource: "user",
    });
    expect(target).toHaveValue("max");
  });

  it("keeps Ultra independent from automatic reasoning discovery", async () => {
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) => ({
        model,
        source: "library",
        fingerprint: "library-deepseek",
        capability: {
          schemaVersion: 2,
          supportStatus: "confirmed_supported",
          controlKind: "graded",
          supportedEfforts: ["low", "high"],
          defaultEffort: "high",
          disableAllowed: false,
          upstream: {
            format: "string",
            parameter: "reasoning_effort",
            effortMap: { low: "low", high: "high", max: "high" },
          },
          source: "provider",
        },
        resolved: {
          supportKind: "effort_levels",
          confidence: "maintained",
          codexSelectableEfforts: ["low", "high", "max"],
          providerAcceptedEfforts: ["low", "high"],
          providerDefaultEffort: "high",
          disableAllowed: false,
          effortMap: { low: "low", high: "high", max: "high" },
        },
        hasDetectionCandidate: false,
        detection: null,
      }),
    );
    const { latestCatalog } = renderCatalogHarness([
      { model: "deepseek-v4-flash" },
    ]);

    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for deepseek-v4-flash",
      }),
    );

    expect(
      await screen.findByText(
        /Automatic discovery resolves capabilities from the current provider, model, and verified declarations/,
      ),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "Unlock Ultra for deepseek-v4-flash",
      }),
    );
    fireEvent.change(
      screen.getByRole("combobox", {
        name: "Send Ultra as (deepseek-v4-flash)",
      }),
      { target: { value: "high" } },
    );

    await waitFor(() => {
      expect(latestCatalog()[0]).toEqual(
        expect.objectContaining({
          codexUltra: {
            enabled: true,
            providerEffort: "high",
            providerEffortSource: "user",
          },
        }),
      );
    });
    expect(latestCatalog()[0].reasoning).toBeUndefined();
  });

  it("renders the resolved reasoning card and lets the user declare an unknown model", async () => {
    renderCatalogHarness([{ model: "qwen3.8" }]);
    await waitFor(() => expect(reasoningApiMocks.resolve).toHaveBeenCalled());
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for qwen3.8",
      }),
    );

    expect(
      await screen.findByText("Unknown (using server default)"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "Uses the server default (no reasoning parameter is sent).",
      ),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Declare manually" }));

    await waitFor(() => {
      expect(
        screen.getByLabelText("qwen3.8 reasoning capability JSON"),
      ).not.toHaveValue("");
    });
  });

  it("adopts a detected reasoning snapshot into the catalog declaration", async () => {
    const detected = createDetectedReasoningOutcome("qwen3.8");
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) => ({
        ...createUnknownReasoningResolution(model),
        hasDetectionCandidate: true,
        detection: detected.found,
      }),
    );
    const { latestCatalog } = renderCatalogHarness([{ model: "qwen3.8" }]);
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for qwen3.8",
      }),
    );

    expect(await screen.findByText("Use detected result")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Use detected result" }),
    );

    await waitFor(() => {
      expect(latestCatalog()[0].reasoning).toEqual(
        expect.objectContaining({
          source: "user_confirmed_detection",
          providerKey: "codex-thirdparty",
          evidenceScope: detected.found.evidenceScope,
          supportedEfforts: ["low", "high"],
          defaultEffort: "high",
          disableAllowed: true,
          upstream: {
            format: "string",
            parameter: "reasoning_effort",
            effortMap: { low: "low", high: "high" },
          },
          outputFormat: "reasoning_content",
        }),
      );
    });
  });

  it("does not adopt a provider reasoning snapshot that advertises no effort levels", async () => {
    const detected: CodexReasoningDiscoveryOutcome = {
      found: {
        providerKey: "codex-thirdparty",
        model: "xiaomi/mimo-v2.6-pro",
        fetchedAt: 1_700_000_000_000,
        source: "openrouter_api",
        reasoning: {
          supportedEfforts: [],
          defaultEffort: null,
          mandatory: false,
          defaultEnabled: null,
        },
      },
    };
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) => ({
        ...createUnknownReasoningResolution(model),
        hasDetectionCandidate: true,
        detection: detected.found,
      }),
    );
    const { latestCatalog } = renderCatalogHarness([
      { model: "xiaomi/mimo-v2.6-pro" },
    ]);
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for xiaomi/mimo-v2.6-pro",
      }),
    );

    expect(
      await screen.findByText("Unknown (using server default)"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Use detected result" }),
    ).not.toBeInTheDocument();
    expect(latestCatalog()[0].reasoning).toBeUndefined();
  });

  it("re-detects a model through the read-only capability command", async () => {
    const detected = createDetectedReasoningOutcome("qwen3.8");
    let redetected = false;
    reasoningApiMocks.resolve.mockImplementation(
      async (_settings, _provider, model) =>
        redetected
          ? {
              ...createUnknownReasoningResolution(model),
              source: "detection",
              capability: {
                schemaVersion: 2,
                supportStatus: "confirmed_supported",
                controlKind: "graded",
                supportedEfforts: ["low", "high"],
                defaultEffort: "high",
                disableAllowed: true,
                upstream: {
                  format: "reasoning_object",
                  parameter: "reasoning.effort",
                },
              },
              resolved: {
                supportKind: "effort_levels",
                confidence: "confirmed",
                codexSelectableEfforts: ["low", "high"],
                providerAcceptedEfforts: ["low", "high"],
                providerDefaultEffort: "high",
                disableAllowed: true,
                effortMap: { low: "low", high: "high" },
              },
              hasDetectionCandidate: true,
              detection: detected.found,
            }
          : createUnknownReasoningResolution(model),
    );
    reasoningApiMocks.trigger.mockImplementationOnce(async () => {
      redetected = true;
      return detected;
    });
    renderCatalogHarness([{ model: "qwen3.8" }]);
    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for qwen3.8",
      }),
    );

    expect(
      await screen.findByRole("button", { name: "Detect again" }),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Detect again" }));

    await waitFor(() => {
      expect(reasoningApiMocks.trigger).toHaveBeenCalledWith(
        expect.objectContaining({
          id: "codex-thirdparty",
          settingsConfig: {
            base_url: "https://api.thirdparty.example/v1",
            config: "",
          },
        }),
        "qwen3.8",
      );
    });
    expect(await screen.findByText("Reasoning supported")).toBeInTheDocument();
  });

  it("keeps built-in reasoning read-only until an explicit override and restores the preset", async () => {
    const preset = codexProviderPresets.find(
      (candidate) => candidate.presetKey === "deepseek",
    )!;
    const maintainedModel = preset.modelCatalog!.find(
      (row) => row.model === "deepseek-v4-pro",
    )!;
    const builtinReasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      ...maintainedModel.reasoning!,
      evidenceScope: {
        transportFingerprint: "maintained-deepseek-transport",
        model: maintainedModel.model,
      },
    };
    vi.mocked(providersApi.bindCodexPresetReasoningEvidence).mockResolvedValue({
      config: preset.config,
      modelCatalog: {
        models: [{ ...maintainedModel, reasoning: builtinReasoning }],
      },
    });
    const { latestCatalog } = renderCatalogHarness(
      [{ model: maintainedModel.model, reasoning: builtinReasoning }],
      {
        presetCatalogModels: [maintainedModel],
        presetConfig: preset.config,
      },
    );

    fireEvent.click(
      screen.getByRole("button", {
        name: "Configure reasoning capabilities for deepseek-v4-pro",
      }),
    );
    const textarea = screen.getByLabelText(
      "deepseek-v4-pro reasoning capability JSON",
    );
    expect(textarea).toHaveAttribute("readonly");
    expect(
      screen.getByText(/Capability source:\s*CCSM-maintained declaration/),
    ).toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Create advanced override" }),
    );
    await waitFor(() => {
      expect(latestCatalog()[0].reasoning?.source).toBe("user");
    });
    expect(
      screen.getByLabelText("deepseek-v4-pro reasoning capability JSON"),
    ).not.toHaveAttribute("readonly");
    expect(
      screen.getByText(
        /Capability source:\s*User declaration \(overrides maintained value\)/,
      ),
    ).toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Restore built-in default" }),
    );
    await waitFor(() => {
      expect(latestCatalog()[0].reasoning).toEqual(builtinReasoning);
    });
    expect(providersApi.bindCodexPresetReasoningEvidence).toHaveBeenCalledWith({
      config: preset.config,
      modelCatalog: { models: [maintainedModel] },
    });
    expect(latestCatalog()[0].reasoning?.evidenceScope).toEqual(
      builtinReasoning.evidenceScope,
    );
    expect(
      screen.getByLabelText("deepseek-v4-pro reasoning capability JSON"),
    ).toHaveAttribute("readonly");
  });
  it("syncs relay models without inferring protocols or suggesting provider splits", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "gpt-5.5", ownedBy: null, contextWindow: 272000 },
      { id: "qwen3.6", ownedBy: null, contextWindow: 128000 },
    ]);
    const {
      latestCatalog,
      latestRouting,
      onRoutingChange,
      onTakeoverEnabledChange,
      onApiFormatChange,
    } = renderAutoSplitHarness();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));

    await waitFor(() => {
      expect(latestCatalog()).toHaveLength(2);
    });
    expect(
      screen.queryByRole("dialog", { name: "Review model sync" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("different models selected different protocols"),
    ).not.toBeInTheDocument();
    expect(latestCatalog()).toEqual([
      expect.objectContaining({ model: "gpt-5.5", enabled: true }),
      expect.objectContaining({ model: "qwen3.6", enabled: true }),
    ]);
    expect(latestCatalog()[0]).not.toHaveProperty("apiFormat");
    expect(latestCatalog()[1]).not.toHaveProperty("apiFormat");
    expect(onRoutingChange).not.toHaveBeenCalled();
    expect(latestRouting().routes).toHaveLength(0);
    expect(onTakeoverEnabledChange).not.toHaveBeenCalled();
    expect(onApiFormatChange).not.toHaveBeenCalled();
  });

  it("keeps the previous model as upstream when the visible catalog model is renamed", async () => {
    const { latestCatalog } = renderCatalogHarness([
      { model: "gpt-5.5", displayName: "Third-party GPT" },
    ]);

    fireEvent.change(screen.getByLabelText("Candidate model name"), {
      target: { value: "gpt-5.5-thirdparty" },
    });

    await waitFor(() => {
      expect(latestCatalog()).toMatchObject([
        {
          model: "gpt-5.5-thirdparty",
          upstreamModel: "gpt-5.5",
        },
      ]);
    });
  });

  it("keeps the top-level protocol unchanged when a single model prefers Responses", async () => {
    const records = [createDeepProbeRecord("gpt-5.5", "open_ai_responses")];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const { onApiFormatChange } = renderCatalogHarness(
      [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
      { shouldShowSpeedTest: true },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    expect(
      screen.getByText("Confirm Chat / Responses probe"),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    expect(
      await screen.findByRole("heading", {
        name: "Codex deep compatibility probe",
      }),
    ).toBeInTheDocument();

    await waitFor(() => {
      expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();
    });
    expect(onApiFormatChange).not.toHaveBeenCalled();
    expect(preflightCodexProviderProtocolCompatibility).toHaveBeenCalledWith(
      expect.objectContaining({
        id: "codex-thirdparty",
        settingsConfig: expect.objectContaining({
          auth: { OPENAI_API_KEY: "sk-test" },
          modelCatalog: {
            models: [expect.objectContaining({ model: "gpt-5.5" })],
          },
        }),
      }),
      expect.any(Function),
      "all_enabled_models",
    );
  });

  it("does not present an empty backend outcome as a successful Qwen probe", async () => {
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      onProgress({
        kind: "batch_finished",
        total: 0,
        verified: 0,
        partial: 0,
        failed: 0,
      });
      return createDeepProbeOutcome([]);
    });
    renderCatalogHarness(
      [{ model: "qwen3.8", upstreamModel: "Qwen/Qwen3.8" }],
      {
        shouldShowSpeedTest: true,
        protocolMode: "manual",
      },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "The backend returned no probe result for enabled model(s): qwen3.8",
    );
    expect(
      screen.queryByText(
        "Completed 0 models: Verified 0, Partial 0, Failed 0.",
      ),
    ).not.toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).toHaveBeenCalledWith(
      expect.anything(),
      expect.any(Function),
      "all_enabled_models",
    );
  });

  it("keeps the top-level protocol unchanged when a single model prefers Chat", async () => {
    const records = [createDeepProbeRecord("qwen3.8", "open_ai_chat")];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const { onApiFormatChange } = renderCatalogHarness(
      [{ model: "qwen3.8", upstreamModel: "Qwen/Qwen3.8" }],
      { shouldShowSpeedTest: true },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await waitFor(() => {
      expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();
    });
    expect(onApiFormatChange).not.toHaveBeenCalled();
  });

  it("sends the exact provider request policy to protocol preflight", async () => {
    const records = [createDeepProbeRecord("qwen3.8", "open_ai_chat")];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    renderCatalogHarness(
      [{ model: "qwen3.8", upstreamModel: "Qwen/Qwen3.8" }],
      {
        providerName: "Qwen relay",
        baseUrl: "https://relay.example/v1/chat/completions",
        shouldShowSpeedTest: true,
        isFullUrl: true,
        customUserAgent: "ccswitch-probe/1.0",
        headersOverride: '{"X-Route":"qwen"}',
        bodyOverride: '{"temperature":0.2}',
        codexChatReasoning: {
          supportsThinking: true,
          supportsEffort: true,
          thinkingParam: "enable_thinking",
          effortParam: "reasoning_effort",
          effortValueMode: "passthrough",
          outputFormat: "reasoning_content",
        },
        promptCacheRouting: "enabled",
        protocolMode: "manual",
        reasoningProjection: "raw_reasoning_text",
        toolSchemaDialect: "moonshot_mfjs",
        historyReplay: "chat_reasoning_content",
      },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await waitFor(() => {
      expect(preflightCodexProviderProtocolCompatibility).toHaveBeenCalled();
    });
    const provider = vi.mocked(preflightCodexProviderProtocolCompatibility).mock
      .calls[0][0];
    expect(provider.meta).toEqual(
      expect.objectContaining({
        apiFormat: "openai_chat",
        isFullUrl: true,
        customUserAgent: "ccswitch-probe/1.0",
        localProxyRequestOverrides: {
          headers: { "x-route": "qwen" },
          body: { temperature: 0.2 },
        },
        codexChatReasoning: expect.objectContaining({
          supportsThinking: true,
          supportsEffort: true,
          thinkingParam: "enable_thinking",
          effortParam: "reasoning_effort",
          outputFormat: "reasoning_content",
        }),
        promptCacheRouting: "enabled",
        codexProtocolMode: "manual",
        codexReasoningProjection: "raw_reasoning_text",
        codexToolSchemaDialect: "moonshot_mfjs",
        codexHistoryReplay: "chat_reasoning_content",
      }),
    );
    expect(provider.settingsConfig.config).toContain(
      'base_url = "https://relay.example/v1/chat/completions"',
    );
    expect(provider.settingsConfig.config).toContain('wire_api = "chat"');
  });

  it("omits disabled catalog models from the deep-probe request", async () => {
    const records = [
      createDeepProbeRecord("model-enabled", "open_ai_responses"),
    ];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    renderCatalogHarness(
      [
        {
          model: "model-enabled",
          upstreamModel: "model-enabled",
          enabled: true,
        },
        {
          model: "model-disabled",
          upstreamModel: "model-disabled",
          enabled: false,
        },
      ],
      { shouldShowSpeedTest: true },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await waitFor(() => {
      expect(preflightCodexProviderProtocolCompatibility).toHaveBeenCalled();
    });
    const provider = vi.mocked(preflightCodexProviderProtocolCompatibility).mock
      .calls[0][0];
    expect(provider.settingsConfig.modelCatalog.models).toEqual([
      expect.objectContaining({ model: "model-enabled" }),
    ]);
  });

  it("invalidates successful readiness for every routing and catalog identity input", async () => {
    vi.mocked(preflightCodexProviderProtocolCompatibility).mockImplementation(
      async (provider, onProgress) => {
        const models = provider.settingsConfig.modelCatalog.models.map(
          (model: { model: string }) => model.model,
        );
        const selectedTransport =
          provider.meta?.apiFormat === "openai_chat"
            ? "open_ai_chat"
            : "open_ai_responses";
        const records = models.map((model: string) =>
          createDeepProbeRecord(model, selectedTransport),
        );
        emitFinishedProgress(records, onProgress);
        return createDeepProbeOutcome(records);
      },
    );
    const { updateIdentity } = renderReadinessIdentityHarness();
    const readinessRegion = screen.getByRole("region", {
      name: "Models and compatibility",
    });
    const readiness = within(readinessRegion);

    const validateCurrentIdentity = async () => {
      fireEvent.click(
        readiness.getByRole("button", { name: "Validate connection" }),
      );
      const confirmation = within(
        screen.getByRole("dialog", {
          name: "Confirm Chat / Responses probe",
        }),
      );
      fireEvent.click(
        confirmation.getByRole("button", { name: "Confirm probe" }),
      );
      expect(
        await readiness.findByText("Ready for MultiRouter"),
      ).toBeInTheDocument();
      const progress = within(
        screen.getByRole("dialog", { name: "Codex deep compatibility probe" }),
      );
      fireEvent.click(progress.getByRole("button", { name: "Close" }));
    };
    const expectInvalidated = async () => {
      await waitFor(
        () => {
          expect(
            readiness.queryByText("Ready for MultiRouter"),
          ).not.toBeInTheDocument();
        },
        { container: readinessRegion },
      );
      expect(
        readiness.getByText("Validate the connection first"),
      ).toBeInTheDocument();
    };

    await validateCurrentIdentity();
    const identityChanges: Array<Partial<ReadinessIdentityState>> = [
      { baseUrl: "https://new.example/v1" },
      { apiKey: "sk-new" },
      { selectedAccountId: "account-new" },
      { customUserAgent: "ccswitch-new" },
      { headersOverride: '{"X-Route":"new"}' },
      { defaultModel: "model-a-alias" },
      {
        catalog: [
          {
            model: "model-a",
            upstreamModel: "model-a",
            inputModalities: ["text", "image"],
            supportsImage: true,
          },
        ],
      },
    ];

    for (const patch of identityChanges) {
      updateIdentity(patch);
      await expectInvalidated();
      await validateCurrentIdentity();
    }
  });

  it("marks persisted editor evidence stale when the draft identity changes", async () => {
    const { updateIdentity } = renderReadinessIdentityHarness(
      {},
      {
        logicalProvider: {
          id: "identity-provider",
          name: "Identity Provider",
          settingsConfig: {
            modelCatalog: { models: [{ model: "model-a" }] },
          },
        },
        adaptation: {
          persistence: "single",
          status: "ready",
          effectiveTransport: "open_ai_chat",
          testedAt: Math.floor(Date.now() / 1000) - 60,
          expiresAt: Math.floor(Date.now() / 1000) + 3600,
          models: [],
        },
      },
    );

    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();

    updateIdentity({ baseUrl: "https://changed.example/v1" });

    await waitFor(() => {
      expect(
        screen.getByText("Validate the connection first"),
      ).toBeInTheDocument();
    });
    expect(screen.queryByText("Ready for MultiRouter")).not.toBeInTheDocument();
    expect(screen.getByText(/expired/)).toBeInTheDocument();
  });

  it("invalidates saved readiness when an excluded model becomes included", async () => {
    const included = {
      model: "model-a",
      upstreamModel: "model-a",
      inputModalities: ["text"],
      supportsImage: false,
    };
    const excluded = {
      model: "model-b",
      upstreamModel: "model-b",
      inputModalities: ["text"],
      supportsImage: false,
      enabled: false,
    };
    const { updateIdentity } = renderReadinessIdentityHarness(
      { catalog: [included, excluded] },
      {
        logicalProvider: {
          id: "identity-provider",
          name: "Identity Provider",
          settingsConfig: { modelCatalog: { models: [included, excluded] } },
        },
        adaptation: {
          persistence: "single",
          status: "ready",
          effectiveTransport: "open_ai_chat",
          testedAt: Math.floor(Date.now() / 1000) - 60,
          expiresAt: Math.floor(Date.now() / 1000) + 3600,
          models: [],
        },
      },
    );
    await waitForReasoningResolution();
    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();

    updateIdentity({
      catalog: [included, { ...excluded, enabled: true }],
    });
    await waitFor(() =>
      expect(
        screen.getByText("Validate the connection first"),
      ).toBeInTheDocument(),
    );
    expect(screen.queryByText("Ready for MultiRouter")).not.toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it("reopens an API-ready source and preserves scoped capabilities while editing", async () => {
    const protocolCapability: NonNullable<
      CodexCatalogModel["protocolCapability"]
    > = {
      schemaVersion: 1,
      source: "provider_api",
      baseUrl: "https://api.thirdparty.example/v1",
      upstreamModel: "api-model",
      supportedEndpoints: ["openai_chat"],
      supportsTools: true,
      supportsStreaming: true,
      supportsToolContinuation: true,
    };
    const { latestCatalog, updateCatalog } = renderCatalogHarness([
      {
        model: "api-alias",
        upstreamModel: "api-model",
        protocolCapability,
      },
    ]);
    await waitForReasoningResolution();

    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();
    expect(screen.getByText("API-declared: 1 model(s)")).toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();

    fireEvent.change(screen.getByLabelText("Menu display name"), {
      target: { value: "Renamed display label" },
    });
    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        expect.objectContaining({
          model: "api-alias",
          displayName: "Renamed display label",
          protocolCapability,
        }),
      ]);
    });
    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();

    const changedCapability = {
      ...protocolCapability,
      supportedEndpoints: ["openai_responses"] as const,
    };
    updateCatalog(
      latestCatalog().map((model) => ({
        ...model,
        protocolCapability: {
          ...changedCapability,
          supportedEndpoints: [...changedCapability.supportedEndpoints],
        },
      })),
    );
    await waitFor(() =>
      expect(latestCatalog()[0].protocolCapability?.supportedEndpoints).toEqual(
        ["openai_responses"],
      ),
    );
    expect(
      within(screen.getByText("Effective protocol").parentElement!).getByText(
        "Responses",
      ),
    ).toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it("invalidates API-declared readiness after endpoint or upstream-model edits", async () => {
    const model: CodexCatalogModel = {
      model: "model-a",
      upstreamModel: "model-a",
      protocolCapability: {
        schemaVersion: 1,
        source: "provider_api",
        baseUrl: "https://old.example/v1",
        upstreamModel: "model-a",
        supportedEndpoints: ["openai_chat"],
        supportsTools: true,
        supportsStreaming: true,
        supportsToolContinuation: true,
      },
    };
    const { updateIdentity } = renderReadinessIdentityHarness({
      catalog: [model],
    });
    await waitForReasoningResolution();
    expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();

    updateIdentity({ baseUrl: "https://changed.example/v1" });
    await waitFor(() =>
      expect(
        screen.getByText("Validate the connection first"),
      ).toBeInTheDocument(),
    );
    expect(screen.queryByText("Ready for MultiRouter")).not.toBeInTheDocument();

    updateIdentity({
      baseUrl: "https://old.example/v1",
      catalog: [{ ...model, upstreamModel: "different-model" }],
    });
    await waitFor(() =>
      expect(
        screen.getByText("Validate the connection first"),
      ).toBeInTheDocument(),
    );
    expect(screen.queryByText("Ready for MultiRouter")).not.toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it.each([
    {
      endpoint: "custom full URL",
      baseUrl: "https://api.thirdparty.example/inference",
      apiFormat: "openai_responses" as const,
    },
    {
      endpoint: "known Responses full URL",
      baseUrl: "https://api.thirdparty.example/v1/responses",
      apiFormat: "openai_chat" as const,
    },
  ])(
    "does not mark a $endpoint ready from conflicting Chat-only API data",
    async ({ baseUrl, apiFormat }) => {
      renderCatalogHarness(
        [
          {
            model: "api-model",
            upstreamModel: "api-model",
            protocolCapability: {
              schemaVersion: 1,
              source: "provider_api",
              baseUrl,
              upstreamModel: "api-model",
              supportedEndpoints: ["openai_chat"],
              supportsTools: true,
              supportsStreaming: true,
              supportsToolContinuation: true,
            },
          },
        ],
        {
          baseUrl,
          apiFormat,
          apiKey: "[redacted]",
          isFullUrl: true,
          openAdvancedOptions: false,
        },
      );
      await waitForReasoningResolution();

      expect(
        screen.getByText("Validate the connection first"),
      ).toBeInTheDocument();
      expect(
        screen.queryByText("Ready for MultiRouter"),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByText("API-declared: 1 model(s)"),
      ).not.toBeInTheDocument();
      expect(
        preflightCodexProviderProtocolCompatibility,
      ).not.toHaveBeenCalled();
    },
  );

  it("retains probe evidence when manual mode overrides the final protocol", async () => {
    const records = [createDeepProbeRecord("model-a", "open_ai_responses")];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const { updateIdentity, onProtocolProbeReceiptIdsChange } =
      renderReadinessIdentityHarness();

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));
    expect(
      await screen.findByText("Ready for MultiRouter"),
    ).toBeInTheDocument();
    onProtocolProbeReceiptIdsChange.mockClear();

    updateIdentity({
      protocolMode: "manual",
      apiFormat: "openai_chat",
      catalog: [
        {
          model: "model-a",
          upstreamModel: "model-a",
          inputModalities: ["text"],
          supportsImage: false,
          apiFormat: "openai_chat",
        },
      ],
    });

    await waitFor(() => {
      expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();
    });
    expect(onProtocolProbeReceiptIdsChange).not.toHaveBeenCalledWith([]);
  });

  it("ignores an older probe completion after a newer provider identity succeeds", async () => {
    const oldProbe = deferred<CodexProviderProtocolPreflightOutcome>();
    const newProbe = deferred<CodexProviderProtocolPreflightOutcome>();
    vi.mocked(preflightCodexProviderProtocolCompatibility).mockImplementation(
      async (provider) =>
        String(provider.settingsConfig.config).includes("old.example")
          ? oldProbe.promise
          : newProbe.promise,
    );
    const { updateIdentity } = renderReadinessIdentityHarness();

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));
    await waitFor(() => {
      expect(preflightCodexProviderProtocolCompatibility).toHaveBeenCalledTimes(
        1,
      );
    });

    updateIdentity({ baseUrl: "https://new.example/v1" });
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Validate connection" }),
      ).toBeEnabled(),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await act(async () => {
      newProbe.resolve(
        createDeepProbeOutcome([
          createDeepProbeRecord("model-a", "open_ai_responses"),
        ]),
      );
      await Promise.resolve();
    });
    expect(
      await screen.findByText("Ready for MultiRouter"),
    ).toBeInTheDocument();

    await act(async () => {
      oldProbe.resolve(
        createDeepProbeOutcome([
          createDeepProbeRecord("model-a", null, "unverified"),
        ]),
      );
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText("Ready for MultiRouter")).toBeInTheDocument();
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    });
  });

  it("keeps per-model selections out of the catalog and drops incomplete receipts", async () => {
    const records = [
      createDeepProbeRecord("gpt-5.5", "open_ai_responses"),
      createDeepProbeRecord("qwen3.6", "open_ai_chat"),
      createDeepProbeRecord("glm-4.5", null, "unverified"),
    ];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const {
      latestCatalog,
      onApiFormatChange,
      onProtocolProbeReceiptIdsChange,
    } = renderCatalogHarness(
      [
        { model: "gpt-5.5", upstreamModel: "gpt-5.5" },
        { model: "qwen3.6", upstreamModel: "qwen3.6" },
        { model: "glm-4.5", upstreamModel: "glm-4.5" },
      ],
      {
        providerName: "Relay",
        shouldShowSpeedTest: true,
      },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await waitFor(() =>
      expect(onProtocolProbeReceiptIdsChange).toHaveBeenLastCalledWith([]),
    );
    expect(latestCatalog()).toEqual([
      expect.objectContaining({ model: "gpt-5.5" }),
      expect.objectContaining({ model: "qwen3.6" }),
      expect.objectContaining({ model: "glm-4.5" }),
    ]);
    expect(latestCatalog()[0]).not.toHaveProperty("apiFormat");
    expect(latestCatalog()[1]).not.toHaveProperty("apiFormat");
    expect(latestCatalog()[2]).not.toHaveProperty("apiFormat");
    expect(
      screen.queryByText("different models selected different protocols"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(
        /some models are Partial\/Failed, so automatic protocol selection is unavailable/,
      ),
    ).toBeInTheDocument();
    expect(onApiFormatChange).not.toHaveBeenCalled();
    expect(
      screen.getByRole("article", { name: "gpt-5.5 probe progress" }),
    ).toHaveTextContent("Selected Responses");
    expect(
      screen.getByRole("article", { name: "qwen3.6 probe progress" }),
    ).toHaveTextContent("Selected Chat Completions");
    expect(
      screen.getByRole("article", { name: "glm-4.5 probe progress" }),
    ).toHaveTextContent("Failed");
  });

  it("marks a fully verified mixed-protocol provider as ready", async () => {
    const records = [
      createDeepProbeRecord("gpt-5.5", "open_ai_responses"),
      createDeepProbeRecord("qwen3.6", "open_ai_chat"),
    ];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const { onApiFormatChange, onProtocolProbeReceiptIdsChange } =
      renderCatalogHarness(
        [
          { model: "gpt-5.5", upstreamModel: "gpt-5.5" },
          { model: "qwen3.6", upstreamModel: "qwen3.6" },
        ],
        { providerName: "Relay", shouldShowSpeedTest: true },
      );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    expect(
      await screen.findByText("Ready for MultiRouter"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        /Saving will split them into two same-protocol providers/,
      ),
    ).toBeInTheDocument();
    expect(onApiFormatChange).not.toHaveBeenCalled();
    expect(onProtocolProbeReceiptIdsChange).toHaveBeenLastCalledWith([
      "receipt-gpt-5.5",
      "receipt-qwen3.6",
    ]);
  });

  it("keeps a model protocol unchanged when probing is only partial", async () => {
    const records = [
      createDeepProbeRecord("qwen3.8", "open_ai_chat", "partial"),
    ];
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockImplementationOnce(async (_provider, onProgress) => {
      emitFinishedProgress(records, onProgress);
      return createDeepProbeOutcome(records);
    });
    const { latestCatalog, onApiFormatChange } = renderCatalogHarness(
      [
        {
          model: "qwen3.8",
          upstreamModel: "Qwen/Qwen3.8",
          apiFormat: "openai_responses",
        },
      ],
      { shouldShowSpeedTest: true },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    await waitFor(() => {
      expect(
        screen.getByRole("article", { name: "qwen3.8 probe progress" }),
      ).toHaveTextContent("Partial");
    });
    expect(latestCatalog()).toEqual([
      expect.objectContaining({
        model: "qwen3.8",
        apiFormat: "openai_responses",
      }),
    ]);
    expect(onApiFormatChange).not.toHaveBeenCalled();
  });

  it("opens the protocol probe confirmation above the full screen provider panel", async () => {
    renderCatalogHarness([{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }], {
      shouldShowSpeedTest: true,
      openAdvancedOptions: false,
    });
    await waitForReasoningResolution();

    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Advanced settings" }),
      );
      fireEvent.click(
        screen.getByRole("button", { name: "Validate connection" }),
      );
    });

    expect(
      screen.getByText(
        "The probe confirmation dialog is open; if you do not see it, press Esc and try again.",
      ),
    ).toBeVisible();
    expect(screen.getByRole("dialog")).toHaveClass("z-[200]");
    expect(
      screen.getByText("Confirm Chat / Responses probe"),
    ).toBeInTheDocument();
  });

  it("keeps catalog fetch and edit controls available when Codex menu mapping is off", async () => {
    renderCatalogHarness([], {
      shouldShowSpeedTest: true,
      takeoverEnabled: false,
      openAdvancedOptions: false,
    });

    fireEvent.click(screen.getByRole("button", { name: "Advanced settings" }));

    const fetchButton = screen.getByRole("button", {
      name: "Sync models",
    });
    const probeButton = screen.getByRole("button", {
      name: "Validate connection",
    });

    expect(fetchButton).toBeVisible();
    expect(probeButton).toBeVisible();
    expect(fetchButton.compareDocumentPosition(probeButton)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    );
    expect(
      screen.getByText("Show in the Codex /model menu"),
    ).toBeInTheDocument();
    expect(screen.getByText("Model catalog details")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Add model" }));

    await waitFor(() => {
      expect(screen.getByLabelText("Candidate model name")).toBeInTheDocument();
      expect(screen.getByLabelText("Context window")).toBeInTheDocument();
    });
  });

  it("fetches and saves catalog context while Codex menu mapping is off", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "gpt-5.5", ownedBy: null, contextWindow: 272000 },
    ]);
    const { latestCatalog } = renderCatalogHarness([], {
      shouldShowSpeedTest: true,
      takeoverEnabled: false,
    });

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));

    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        {
          model: "gpt-5.5",
          displayName: "gpt-5.5",
          upstreamModel: "gpt-5.5",
          contextWindow: "272000",
          enabled: true,
        },
      ]);
    });
    expect(
      screen.queryByRole("dialog", { name: "Review model sync" }),
    ).not.toBeInTheDocument();
  });

  it("preserves fetched image support and updates existing rows to explicit text-only capabilities", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      {
        id: "vision-model",
        ownedBy: null,
        inputModalities: ["text", "image"],
        supportsImage: true,
      },
      {
        id: "text-model",
        ownedBy: null,
        inputModalities: ["text"],
        supportsImage: false,
      },
    ]);
    const { latestCatalog } = renderCatalogHarness([
      {
        model: "text-model",
        upstreamModel: "text-model",
        displayName: "Existing text model",
        inputModalities: ["text", "image"],
        supportsImage: true,
      },
    ]);

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();

    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        {
          model: "text-model",
          upstreamModel: "text-model",
          displayName: "Existing text model",
          contextWindow: "",
          inputModalities: ["text"],
          supportsImage: false,
        },
        {
          model: "vision-model",
          upstreamModel: "vision-model",
          displayName: "vision-model",
          contextWindow: "",
          inputModalities: ["text", "image"],
          supportsImage: true,
          enabled: false,
        },
      ]);
    });
  });

  it("points users to fetch models when protocol probing has no catalog", async () => {
    renderCatalogHarness([], { shouldShowSpeedTest: true });

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );

    expect(await screen.findByRole("status")).toHaveTextContent(
      "Sync models in “Models and compatibility” first, or enable/add at least one model in Advanced settings before validating.",
    );
    expect(
      screen.queryByText("Confirm Chat / Responses probe"),
    ).not.toBeInTheDocument();
    const fetchButton = screen.getByRole("button", {
      name: "Sync models",
    });
    expect(fetchButton).toHaveClass("border-blue-500");
    await waitFor(() =>
      expect(HTMLElement.prototype.scrollIntoView).toHaveBeenCalled(),
    );
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it("points users to enable a model when every catalog model is disabled", async () => {
    renderCatalogHarness(
      [
        {
          model: "disabled-model",
          upstreamModel: "disabled-model",
          enabled: false,
        },
      ],
      { shouldShowSpeedTest: true },
    );

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );

    expect(await screen.findByRole("status")).toHaveTextContent(
      "Sync models in “Models and compatibility” first, or enable/add at least one model in Advanced settings before validating.",
    );
    expect(
      screen.queryByText("Confirm Chat / Responses probe"),
    ).not.toBeInTheDocument();
    expect(preflightCodexProviderProtocolCompatibility).not.toHaveBeenCalled();
  });

  it("surfaces protocol probe exceptions inline instead of looking frozen", async () => {
    vi.mocked(
      preflightCodexProviderProtocolCompatibility,
    ).mockRejectedValueOnce(new Error("backend timeout"));
    renderCatalogHarness([{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }], {
      shouldShowSpeedTest: true,
    });

    fireEvent.click(
      screen.getByRole("button", { name: "Validate connection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Confirm probe" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Probe interrupted: backend timeout",
    );
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(
      screen.getByRole("button", { name: "Validate connection" }),
    ).toBeEnabled();
  });

  it("merges fetched models by upstream model without overwriting a visible alias", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "gpt-5.5", ownedBy: null, contextWindow: 272000 },
    ]);
    const { latestCatalog } = renderCatalogHarness([
      {
        model: "gpt-5.5-thirdparty",
        upstreamModel: "gpt-5.5",
        displayName: "Third-party GPT",
      },
    ]);

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();

    await waitFor(() => {
      expect(latestCatalog()).toEqual([
        {
          model: "gpt-5.5-thirdparty",
          upstreamModel: "gpt-5.5",
          displayName: "Third-party GPT",
          contextWindow: "272000",
        },
      ]);
    });
  });

  it("falls back to data-plane models when AgentPlan AK/SK is missing but API Key exists", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "ark-code-latest", ownedBy: "volcengine" },
      { id: "doubao-seed-1.6", ownedBy: "volcengine" },
    ]);
    const { latestCatalog } = renderCatalogHarness(
      [{ model: "ark-code-latest", upstreamModel: "ark-code-latest" }],
      {
        providerName: "火山Agentplan",
        partnerPromotionKey: "volcengine_agentplan",
        baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
      },
    );

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();

    await waitFor(() => {
      expect(fetchModelsForConfig).toHaveBeenCalledWith(
        "https://ark.cn-beijing.volces.com/api/coding/v3",
        "sk-test",
        false,
        undefined,
        "",
        undefined,
      );
      expect(latestCatalog().map((model) => model.model)).toEqual([
        "ark-code-latest",
        "doubao-seed-1.6",
      ]);
    });
  });

  it("keeps AgentPlan catalog when both inference key and AK/SK are missing", async () => {
    const { latestCatalog } = renderCatalogHarness(
      [{ model: "ark-code-latest", upstreamModel: "ark-code-latest" }],
      {
        providerName: "火山Agentplan",
        partnerPromotionKey: "volcengine_agentplan",
        baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
        apiKey: "",
      },
    );
    await waitForReasoningResolution();

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));

    expect(fetchModelsForConfig).not.toHaveBeenCalled();
    expect(latestCatalog()).toEqual([
      { model: "ark-code-latest", upstreamModel: "ark-code-latest" },
    ]);
  });

  it("fetches AgentPlan models through Volcengine OpenAPI when AK/SK credentials exist", async () => {
    vi.mocked(fetchModelsForConfig).mockResolvedValueOnce([
      { id: "doubao-seed-1.6", ownedBy: "volcengine" },
    ]);
    const { latestCatalog } = renderCatalogHarness(
      [{ model: "ark-code-latest", upstreamModel: "ark-code-latest" }],
      {
        providerName: "火山Agentplan",
        partnerPromotionKey: "volcengine_agentplan",
        baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
        planAccessKeyId: "AKLTtest",
        planSecretAccessKey: "secret",
      },
    );

    fireEvent.click(screen.getByRole("button", { name: "Sync models" }));
    await applyModelSyncReview();

    await waitFor(() => {
      expect(fetchModelsForConfig).toHaveBeenCalledWith(
        "https://ark.cn-beijing.volces.com/api/coding/v3",
        "sk-test",
        false,
        undefined,
        "",
        {
          action: "ListArkAgentPlanModel",
          accessKeyId: "AKLTtest",
          secretAccessKey: "secret",
        },
      );
      expect(latestCatalog().map((model) => model.model)).toEqual([
        "ark-code-latest",
        "doubao-seed-1.6",
      ]);
    });
  });

  it("uses explicit removal and arrows for catalog retention and order", async () => {
    const { latestCatalog } = renderCatalogHarness([
      { model: "model-a", upstreamModel: "model-a" },
      { model: "model-b", upstreamModel: "model-b" },
      { model: "model-c", upstreamModel: "model-c" },
    ]);

    fireEvent.click(screen.getByRole("button", { name: "Remove model-b" }));

    await waitFor(() => {
      expect(latestCatalog().map((model) => model.model)).toEqual([
        "model-a",
        "model-c",
      ]);
    });

    fireEvent.click(screen.getAllByTitle("Move up")[1]);

    await waitFor(() => {
      expect(latestCatalog().map((model) => model.model)).toEqual([
        "model-c",
        "model-a",
      ]);
    });
  });

  it("hides the legacy route editor while retaining the supplied routing state", () => {
    const { latestRouting } = renderRoutingHarness({
      enabled: true,
      defaultRouteId: "deepseek",
      routes: [
        {
          id: "deepseek",
          label: "DeepSeek",
          enabled: true,
          match: { models: ["deepseek-v4-flash"], prefixes: [] },
          upstream: {
            baseUrl: "https://api.deepseek.example",
            apiFormat: "openai_chat",
            auth: { source: "provider_config" },
          },
          capabilities: { textOnly: true, inputModalities: ["text"] },
        },
      ],
    });

    expect(screen.queryByText("Codex MultiRouter")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Add route" }),
    ).not.toBeInTheDocument();
    expect(latestRouting()).toMatchObject({
      enabled: true,
      defaultRouteId: "deepseek",
      routes: [{ id: "deepseek" }],
    });
  });

  it("places the explained custom menu projection control last in advanced options", () => {
    renderCatalogHarness([], {
      shouldShowSpeedTest: false,
      takeoverEnabled: true,
      openAdvancedOptions: false,
    });

    expect(
      screen.queryByText("Show in the Codex /model menu"),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Advanced settings" }));

    const overrides = screen.getByText("Local proxy request overrides", {
      exact: true,
    });
    const projection = screen.getByText("Show in the Codex /model menu");
    expect(projection).toBeInTheDocument();
    expect(
      overrides.compareDocumentPosition(projection) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      screen.getByText(
        /It does not control provider, proxy, or MultiRouter availability/,
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        /disable it only when maintaining your own model_catalog_json/,
      ),
    ).toBeInTheDocument();
  });

  it("does not offer a menu projection opt-out for maintained presets", () => {
    renderCatalogHarness([], {
      allowModelMenuProjectionToggle: false,
      openAdvancedOptions: false,
    });

    fireEvent.click(screen.getByRole("button", { name: "Advanced settings" }));

    expect(
      screen.queryByText("Show in the Codex /model menu"),
    ).not.toBeInTheDocument();
  });
});
