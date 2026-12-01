import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { StrictMode, type ComponentProps } from "react";
import { describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { toast } from "sonner";
import { ProviderForm } from "@/components/providers/forms/ProviderForm";
import { CodexProviderSetCancelled } from "@/components/providers/forms/useCodexProviderSetSave";
import type { CodexCatalogModel, Provider } from "@/types";
import { codexProviderPresets } from "@/config/codexProviderPresets";
import type { ManagedAuthStatus } from "@/lib/api/auth";
import * as providerConfigUtils from "@/utils/providerConfigUtils";
import { readCodexModelProtocolCapability } from "@/lib/codexProtocolCapability";
import { createSingleCodexProtocolLabAdapter } from "@/lib/protocol-lab/codex-adapters";

const codexCandidateApiMocks = vi.hoisted(() => ({
  validateProviderCandidate: vi.fn(),
  bindCodexPresetReasoningEvidence: vi.fn(),
  getTeProviderDescriptor: vi.fn().mockResolvedValue(null),
  authGetStatus: vi.fn().mockResolvedValue({ authenticated: false }),
}));

vi.mock("@/lib/query", () => ({
  useSettingsQuery: () => ({ data: null }),
}));

vi.mock("@/hooks/useCopilotAuth", () => ({
  useCopilotAuth: () => ({ isAuthenticated: false }),
}));

vi.mock("@/hooks/useOpenClaw", () => ({
  useOpenClawLiveProviderIds: () => ({ data: [], isLoading: false }),
}));

vi.mock("@/hooks/useHermes", () => ({
  useHermesLiveProviderIds: () => ({ data: [], isLoading: false }),
}));

vi.mock("@/lib/api", async () => {
  const actual = await vi.importActual<typeof import("@/lib/api")>("@/lib/api");
  return {
    ...actual,
    authApi: {
      authGetStatus: codexCandidateApiMocks.authGetStatus,
      authStartLogin: vi.fn(),
      authPollForAccount: vi.fn(),
      authLogout: vi.fn(),
      authRemoveAccount: vi.fn(),
      authSetDefaultAccount: vi.fn(),
    },
    configApi: {
      getCommonConfigSnippet: vi.fn().mockResolvedValue(null),
      saveCommonConfigSnippet: vi.fn(),
      deleteCommonConfigSnippet: vi.fn(),
    },
    codexSubagentV2Api: {
      ...actual.codexSubagentV2Api,
      validateProviderCandidate: (...args: unknown[]) =>
        codexCandidateApiMocks.validateProviderCandidate(...args),
    },
    providersApi: {
      ...actual.providersApi,
      bindCodexPresetReasoningEvidence: (...args: unknown[]) =>
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence(...args),
      migrateCodexOfficialAuthOwnership: vi.fn().mockResolvedValue({
        state: "already_current",
        conflictingRouterIds: [],
      }),
      getTeProviderDescriptor: (...args: unknown[]) =>
        codexCandidateApiMocks.getTeProviderDescriptor(...args),
    },
  };
});

vi.mock("@/components/providers/forms/ProviderAdvancedConfig", () => ({
  ProviderAdvancedConfig: () => (
    <section aria-label="provider-advanced-config" />
  ),
}));

vi.mock("@/components/providers/forms/CodexConfigEditor", () => ({
  default: ({
    authValue,
    configValue,
  }: {
    authValue: string;
    configValue: string;
  }) => (
    <section aria-label="codex-config-editor">
      <pre
        contentEditable
        suppressContentEditableWarning
        data-testid="codex-auth-editor"
      >
        {authValue}
      </pre>
      <pre
        contentEditable
        suppressContentEditableWarning
        data-testid="codex-config-editor"
      >
        {configValue}
      </pre>
    </section>
  ),
}));

vi.mock("@/components/providers/forms/OpenClawFormFields", () => ({
  OpenClawFormFields: ({
    isTokenExchangeProvider,
    teProvider,
  }: {
    isTokenExchangeProvider?: boolean;
    teProvider?: { expectedPartnerAic?: string };
  }) => (
    <section data-testid="openclaw-provider-fields">
      <span data-testid="openclaw-provider-type">
        {isTokenExchangeProvider ? "token_exchange" : "ordinary"}
      </span>
      <span data-testid="te-provider-draft-aic">
        {teProvider?.expectedPartnerAic}
      </span>
    </section>
  ),
}));

vi.mock("@/components/JsonEditor", () => ({
  default: () => <section data-testid="provider-json-editor" />,
}));

vi.mock("@/components/providers/forms/CodexFormFields", () => ({
  CodexFormSaveFeedback: ({ saveError }: { saveError?: string }) => (
    <div role="alert">{saveError}</div>
  ),
  CodexFormFields: ({
    codexApiKey,
    codexBaseUrl,
    catalogModels,
    presetCatalogModels,
    takeoverEnabled,
    allowModelMenuProjectionToggle,
    isCanonicalOfficial,
    officialAccountId,
    officialManagedOAuth,
    onApiKeyChange,
    onTakeoverEnabledChange,
    onCatalogModelsChange,
    onProtocolProbeReceiptIdsChange,
    onProtocolModeChange,
    onProtocolOverridesChange,
    onApiFormatChange,
  }: {
    codexApiKey: string;
    codexBaseUrl: string;
    catalogModels?: Array<{
      model: string;
      contextWindow?: number | string;
      reasoning?: unknown;
    }>;
    presetCatalogModels?: Array<{ model: string; reasoning?: unknown }>;
    takeoverEnabled: boolean;
    allowModelMenuProjectionToggle?: boolean;
    isCanonicalOfficial?: boolean;
    officialAccountId?: string | null;
    officialManagedOAuth?: boolean;
    onApiKeyChange?: (value: string) => void;
    onTakeoverEnabledChange?: (value: boolean) => void;
    onCatalogModelsChange?: (
      models: Array<{ model: string; contextWindow?: number | string }>,
    ) => void;
    onProtocolProbeReceiptIdsChange?: (receiptIds: string[]) => void;
    onProtocolModeChange?: (mode: "auto" | "manual") => void;
    onProtocolOverridesChange?: (
      overrides: Record<string, "openai_chat" | "openai_responses">,
    ) => void;
    onApiFormatChange?: (format: "openai_chat" | "openai_responses") => void;
  }) => (
    <section aria-label="codex-provider-details">
      <div data-testid="codex-api-key">{codexApiKey}</div>
      <div data-testid="codex-base-url">{codexBaseUrl}</div>
      <div data-testid="codex-takeover">
        {takeoverEnabled ? "enabled" : "disabled"}
      </div>
      <div data-testid="codex-menu-projection-editability">
        {allowModelMenuProjectionToggle ? "editable" : "managed"}
      </div>
      <div data-testid="codex-official-context-source">
        {isCanonicalOfficial
          ? officialManagedOAuth
            ? `managed:${officialAccountId ?? ""}`
            : "public"
          : "third-party"}
      </div>
      <button
        type="button"
        onClick={() => onTakeoverEnabledChange?.(!takeoverEnabled)}
      >
        mock-toggle-projection
      </button>
      <div data-testid="codex-catalog-json">
        {JSON.stringify(catalogModels ?? [])}
      </div>
      <div data-testid="codex-catalog">
        {(catalogModels ?? []).map((model) => model.model).join(",")}
      </div>
      <div data-testid="codex-preset-reasoning-models">
        {(presetCatalogModels ?? [])
          .filter((model) => model.reasoning)
          .map((model) => model.model)
          .join(",")}
      </div>
      <button
        type="button"
        onClick={() =>
          onCatalogModelsChange?.([{ model: "gpt-5.5", contextWindow: 272000 }])
        }
      >
        mock-set-catalog
      </button>
      <button type="button" onClick={() => onCatalogModelsChange?.([])}>
        mock-clear-catalog
      </button>
      <button type="button" onClick={() => onApiKeyChange?.("sk-test")}>
        mock-set-api-key
      </button>
      <button
        type="button"
        onClick={() => onProtocolProbeReceiptIdsChange?.(["receipt-model-a"])}
      >
        mock-set-probe-receipts
      </button>
      <button
        type="button"
        onClick={() => {
          onProtocolModeChange?.("manual");
          onApiFormatChange?.("openai_chat");
        }}
      >
        mock-set-manual-chat
      </button>
      <button
        type="button"
        onClick={() => {
          onProtocolModeChange?.("auto");
          onProtocolOverridesChange?.({});
        }}
      >
        mock-set-auto-protocol
      </button>
      <button
        type="button"
        onClick={() =>
          onProtocolOverridesChange?.({ "model-a": "openai_chat" })
        }
      >
        mock-set-protocol-override
      </button>
    </section>
  ),
  buildSplitCodexProviderSuggestionForFetchedModels: vi.fn(),
}));

function renderProviderForm(
  props: Partial<ComponentProps<typeof ProviderForm>> = {},
  providers?: Record<string, Provider>,
  suppliedQueryClient?: QueryClient,
) {
  const queryClient =
    suppliedQueryClient ??
    new QueryClient({
      defaultOptions: {
        queries: { retry: false },
        mutations: { retry: false },
      },
    });
  if (providers) {
    queryClient.setQueryDefaults(["providers", "codex"], {
      staleTime: Infinity,
    });
    queryClient.setQueryData(["providers", "codex"], {
      providers,
      currentProviderId: "",
    });
  }

  return render(
    <QueryClientProvider client={queryClient}>
      <ProviderForm
        appId="codex"
        submitLabel="添加"
        onSubmit={vi.fn()}
        onCancel={vi.fn()}
        showButtons={false}
        {...props}
      />
    </QueryClientProvider>,
  );
}

const legacyTeProviderSettings = {
  api: "openai-completions",
  baseUrl: "http://127.0.0.1:9814/v1",
  apiKey: "te-provider-placeholder-not-a-secret",
  models: [{ id: "qwen3.8", name: "Qwen 3.8" }],
  teProvider: {
    sidecarUrl: "http://127.0.0.1:9814",
    expectedPartnerAic: "partner-aic",
    protocolVersion: "te-provider.v1",
    bindingDelivery: "gateway-plugin",
    models: [{ id: "qwen3.8", name: "Qwen 3.8" }],
  },
};

function managedCodexStatus(defaultAccountId: string): ManagedAuthStatus {
  return {
    provider: "codex_oauth",
    authenticated: true,
    default_account_id: defaultAccountId,
    migration_error: null,
    auth_error: null,
    accounts: ["account-a", "account-b"].map((id) => ({
      id,
      provider: "codex_oauth",
      login: `synthetic-${id}`,
      avatar_url: null,
      authenticated_at: 1,
      is_default: id === defaultAccountId,
      github_domain: "",
      requires_reauth: false,
    })),
  };
}

function managedCodexQueryClient(defaultAccountId: string) {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });
  queryClient.setQueryData(
    ["managed-auth-status", "codex_oauth"],
    managedCodexStatus(defaultAccountId),
  );
  return queryClient;
}

describe("ProviderForm Codex preset selection", () => {
  beforeEach(() => {
    codexCandidateApiMocks.authGetStatus
      .mockReset()
      .mockResolvedValue({ authenticated: false });
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence
      .mockReset()
      .mockImplementation(async (settings: Record<string, unknown>) => {
        const result = structuredClone(settings);
        const catalog = result.modelCatalog as { models: CodexCatalogModel[] };
        catalog.models = catalog.models.map((model) => ({
          ...model,
          ...(model.reasoning
            ? {
                reasoning: {
                  ...model.reasoning,
                  evidenceScope: {
                    transportFingerprint: "a".repeat(64),
                    model: model.model.toLowerCase(),
                  },
                },
              }
            : {}),
        }));
        return result;
      });
    codexCandidateApiMocks.validateProviderCandidate
      .mockReset()
      .mockResolvedValue(undefined);
  });

  it("binds only the credential-free fresh preset catalog and applies returned scoped evidence", async () => {
    renderProviderForm();
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));

    await waitFor(() => {
      expect(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence,
      ).toHaveBeenCalledOnce();
      expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
        "https://api.deepseek.com",
      );
    });
    const preset = codexProviderPresets.find(
      (item) => item.presetKey === "deepseek",
    )!;
    expect(
      codexCandidateApiMocks.bindCodexPresetReasoningEvidence,
    ).toHaveBeenCalledWith({
      config: preset.config,
      modelCatalog: { models: preset.modelCatalog },
    });
    const rows = JSON.parse(
      screen.getByTestId("codex-catalog-json").textContent!,
    );
    expect(rows[0].reasoning.evidenceScope).toEqual({
      transportFingerprint: "a".repeat(64),
      model: rows[0].model.toLowerCase(),
    });
    expect(preset.modelCatalog?.[0].reasoning?.evidenceScope).toBeUndefined();
  });

  it("does not rebind saved maintained automatic evidence on mount or rerender", async () => {
    const initialData = {
      name: "Saved DeepSeek",
      settingsConfig: {
        auth: {},
        config: codexProviderPresets.find(
          (item) => item.presetKey === "deepseek",
        )!.config,
        modelCatalog: {
          models: [
            {
              model: "saved-model",
              reasoning: { supportedEfforts: ["high"], source: "builtin" },
            },
          ],
        },
      },
      meta: { codexPresetId: "deepseek" },
    } as Partial<Provider>;
    const view = renderProviderForm({ initialData });
    await waitFor(() =>
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "saved-model",
      ),
    );
    view.rerender(
      <QueryClientProvider client={new QueryClient()}>
        <ProviderForm
          appId="codex"
          submitLabel="Save"
          onSubmit={vi.fn()}
          onCancel={vi.fn()}
          initialData={initialData}
        />
      </QueryClientProvider>,
    );
    expect(
      codexCandidateApiMocks.bindCodexPresetReasoningEvidence,
    ).not.toHaveBeenCalled();
    expect(
      JSON.parse(screen.getByTestId("codex-catalog-json").textContent!)[0]
        .reasoning.evidenceScope,
    ).toBeUndefined();
  });

  it("keeps the prior draft and blocks all submission while fresh preset binding is pending", async () => {
    let resolveBinding!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveBinding = resolve;
        }),
    );
    const onSubmit = vi.fn();
    const onSubmittingChange = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      onSubmittingChange,
    });
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));

    expect(screen.getByRole("status")).toHaveTextContent(
      "Preparing provider preset",
    );
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(screen.getByLabelText("provider.name")).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "mock-set-api-key" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Custom model source" }),
    ).not.toBeDisabled();
    expect(onSubmittingChange).toHaveBeenLastCalledWith(true);
    expect(screen.getByTestId("codex-catalog")).toBeEmptyDOMElement();
    fireEvent.submit(document.getElementById("provider-form")!);
    await act(async () => {});
    expect(onSubmit).not.toHaveBeenCalled();
    await act(async () => {
      resolveBinding(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
          .calls[0][0],
      );
    });
    expect(screen.getByRole("button", { name: "Save" })).not.toBeDisabled();
    expect(onSubmittingChange).toHaveBeenLastCalledWith(false);
  });

  it("makes expanded contenteditable expert editors inert while fresh preset binding is pending", async () => {
    let resolveBinding!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveBinding = resolve;
        }),
    );
    renderProviderForm();
    const authEditor = screen.getByTestId("codex-auth-editor");
    const configEditor = screen.getByTestId("codex-config-editor");
    expect(authEditor).toHaveAttribute("contenteditable", "true");
    expect(configEditor).toHaveAttribute("contenteditable", "true");
    expect(authEditor.closest("fieldset")).not.toHaveAttribute("inert");

    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));

    // Native disabled only covers form controls, not CodeMirror's editable DOM.
    // JSDOM does not implement native inert interaction, so assert the browser
    // boundary around both already-mounted expanded expert editor surfaces.
    expect(authEditor.closest("fieldset")).toHaveAttribute("inert", "");
    expect(configEditor.closest("fieldset")).toHaveAttribute("inert", "");
    expect(
      screen
        .getByRole("button", { name: "Custom model source" })
        .closest("[inert]"),
    ).toBeNull();

    await act(async () => {
      resolveBinding(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
          .calls[0][0],
      );
    });
    expect(authEditor.closest("fieldset")).not.toHaveAttribute("inert");
    expect(configEditor.closest("fieldset")).not.toHaveAttribute("inert");
  });

  it("rejects stale bindings after a newer preset selection", async () => {
    let resolveFirst!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveFirst = resolve;
        }),
    );
    renderProviderForm();
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
    fireEvent.click(screen.getByRole("button", { name: /Zhipu GLM$/ }));
    await waitFor(() =>
      expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
        "https://open.bigmodel.cn/api/v1",
      ),
    );
    await act(async () => {
      resolveFirst(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
          .calls[0][0],
      );
    });
    expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
      "https://open.bigmodel.cn/api/v1",
    );
    expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
      "glm-5.4,glm-5.3,glm-5-turbo",
    );
  });

  it("invalidates delayed preset binding when switching to custom", async () => {
    let resolveBinding!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveBinding = resolve;
        }),
    );
    renderProviderForm();
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
    fireEvent.click(
      screen.getByRole("button", { name: "Custom model source" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    await act(async () => {
      resolveBinding(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
          .calls[0][0],
      );
    });
    expect(screen.getByTestId("codex-catalog")).toBeEmptyDOMElement();
    expect(screen.getByTestId("codex-api-key")).toHaveTextContent("sk-test");
    expect(
      screen.getByTestId("codex-menu-projection-editability"),
    ).toHaveTextContent("editable");
  });

  it("invalidates delayed preset binding when the component hydrates a saved provider", async () => {
    let resolveBinding!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveBinding = resolve;
        }),
    );
    const view = renderProviderForm();
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
    const initialData = {
      name: "Saved source",
      settingsConfig: {
        auth: {},
        config:
          'model_provider = "saved"\n[model_providers.saved]\nbase_url = "https://saved.example/v1"',
        modelCatalog: { models: [{ model: "saved-only" }] },
      },
      meta: { codexPresetId: "deepseek" },
    } as Partial<Provider>;
    view.rerender(
      <QueryClientProvider client={new QueryClient()}>
        <ProviderForm
          appId="codex"
          submitLabel="Save"
          onSubmit={vi.fn()}
          onCancel={vi.fn()}
          initialData={initialData}
        />
      </QueryClientProvider>,
    );
    await waitFor(() =>
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "saved-only",
      ),
    );
    await act(async () => {
      resolveBinding(
        codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
          .calls[0][0],
      );
    });
    expect(screen.getByTestId("codex-catalog")).toHaveTextContent("saved-only");
    expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
      "https://saved.example/v1",
    );
    expect(
      codexCandidateApiMocks.bindCodexPresetReasoningEvidence,
    ).toHaveBeenCalledOnce();
  });

  it("does not clear a newer pending selection when an old binding fails", async () => {
    let rejectFirst!: (error: Error) => void;
    let resolveSecond!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence
      .mockImplementationOnce(
        () =>
          new Promise((_, reject) => {
            rejectFirst = reject;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<Record<string, unknown>>((resolve) => {
            resolveSecond = resolve;
          }),
      );
    const errorToast = vi.spyOn(toast, "error");
    try {
      renderProviderForm({ showButtons: true, submitLabel: "Save" });
      fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
      fireEvent.click(screen.getByRole("button", { name: /Zhipu GLM$/ }));
      await act(async () => {
        rejectFirst(new Error("Stale failure"));
      });
      expect(errorToast).not.toHaveBeenCalled();
      expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
      expect(screen.getByRole("status")).toHaveTextContent(
        "Preparing provider preset",
      );
      await act(async () => {
        resolveSecond(
          codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock
            .calls[1][0],
        );
      });
      expect(screen.getByRole("button", { name: "Save" })).not.toBeDisabled();
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "glm-5.4,glm-5.3,glm-5-turbo",
      );
    } finally {
      errorToast.mockRestore();
    }
  });

  it("does not reapply a deferred selection after StrictMode unmount and remount", async () => {
    let resolveBinding!: (settings: Record<string, unknown>) => void;
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockImplementationOnce(
      () =>
        new Promise<Record<string, unknown>>((resolve) => {
          resolveBinding = resolve;
        }),
    );
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const view = render(
      <StrictMode>
        <QueryClientProvider client={client}>
          <ProviderForm
            appId="codex"
            submitLabel="Save"
            onSubmit={vi.fn()}
            onCancel={vi.fn()}
          />
        </QueryClientProvider>
      </StrictMode>,
    );
    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
    const request =
      codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mock.calls[0][0];
    view.unmount();
    renderProviderForm();
    fireEvent.click(
      screen.getByRole("button", { name: "Custom model source" }),
    );
    await act(async () => {
      resolveBinding(request);
    });
    expect(screen.getByTestId("codex-catalog")).toBeEmptyDOMElement();
    expect(
      screen.getByTestId("codex-menu-projection-editability"),
    ).toHaveTextContent("editable");
    expect(
      codexCandidateApiMocks.bindCodexPresetReasoningEvidence,
    ).toHaveBeenCalledOnce();
  });

  it("preserves the prior draft and reports a safe error when fresh binding fails", async () => {
    const errorToast = vi.spyOn(toast, "error");
    codexCandidateApiMocks.bindCodexPresetReasoningEvidence.mockRejectedValueOnce(
      new Error("synthetic-sensitive-diagnostic-do-not-display"),
    );
    try {
      renderProviderForm();
      fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
      fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));
      await waitFor(() =>
        expect(errorToast).toHaveBeenCalledWith(
          "Could not prepare provider preset. The existing draft was preserved. Please try again.",
        ),
      );
      expect(screen.getByTestId("codex-catalog")).toBeEmptyDOMElement();
      expect(screen.getByTestId("codex-api-key")).toHaveTextContent("sk-test");
      expect(document.body.textContent).not.toContain(
        "synthetic-sensitive-diagnostic-do-not-display",
      );
    } finally {
      errorToast.mockRestore();
    }
  });

  it("follows the current default OAuth account for official context discovery without changing the selected binding", async () => {
    const queryClient = managedCodexQueryClient("account-a");
    renderProviderForm(
      {
        providerId: "codex-official",
        initialData: {
          name: "OpenAI Official",
          category: "official",
          settingsConfig: {
            auth: { OPENAI_API_KEY: null },
            config: 'model = "native-official-model"\n',
            modelCatalog: { models: [] },
          },
          meta: { codexOfficialAuth: { mode: "managed_oauth" } },
        },
      },
      undefined,
      queryClient,
    );

    expect(
      screen.getByTestId("codex-official-context-source"),
    ).toHaveTextContent("managed:account-a");

    await act(async () => {
      queryClient.setQueryData(
        ["managed-auth-status", "codex_oauth"],
        managedCodexStatus("account-b"),
      );
    });

    await waitFor(() =>
      expect(
        screen.getByTestId("codex-official-context-source"),
      ).toHaveTextContent("managed:account-b"),
    );

    expect(
      screen.getByRole("combobox", { name: "CCSM OAuth 固定账号" }),
    ).toHaveValue("");
  });

  it("keeps an explicit official context OAuth account pinned when the default account changes", async () => {
    const queryClient = managedCodexQueryClient("account-a");
    renderProviderForm(
      {
        providerId: "codex-official",
        initialData: {
          name: "OpenAI Official",
          category: "official",
          settingsConfig: {
            auth: { OPENAI_API_KEY: null },
            config: 'model = "native-official-model"\n',
            modelCatalog: { models: [] },
          },
          meta: {
            codexOfficialAuth: {
              mode: "managed_oauth",
              accountId: "account-a",
            },
          },
        },
      },
      undefined,
      queryClient,
    );

    expect(
      screen.getByTestId("codex-official-context-source"),
    ).toHaveTextContent("managed:account-a");

    await act(async () => {
      queryClient.setQueryData(
        ["managed-auth-status", "codex_oauth"],
        managedCodexStatus("account-b"),
      );
    });

    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "CCSM OAuth 固定账号" }),
      ).toHaveValue("account-a"),
    );
    expect(
      screen.getByTestId("codex-official-context-source"),
    ).toHaveTextContent("managed:account-a");
  });

  it("preserves the official catalog and native config when switching authentication", async () => {
    codexCandidateApiMocks.authGetStatus.mockResolvedValue({
      authenticated: true,
      accounts: [
        {
          id: "managed-account",
          login: "test-account",
          is_default: true,
          requires_reauth: false,
        },
      ],
    });
    const onSubmit = vi.fn();
    const config = 'model = "official-disabled"\n';
    const catalog = {
      models: [
        {
          model: "official-active",
          upstreamModel: "upstream-active",
          contextWindow: 272000,
        },
        { model: "official-disabled", enabled: false },
      ],
      spawnAgentModels: ["official-active"],
    };
    renderProviderForm({
      providerId: "codex-official",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "OpenAI Official",
        category: "official",
        settingsConfig: {
          auth: { OPENAI_API_KEY: null },
          config,
          modelCatalog: catalog,
        },
        meta: { codexOfficialAuth: { mode: "desktop_current_login" } },
      },
    });

    expect(
      screen.getByTestId("codex-official-context-source"),
    ).toHaveTextContent("public");
    fireEvent.change(
      await screen.findByRole("combobox", { name: "官方认证方式" }),
      { target: { value: "managed_oauth" } },
    );
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "CCSM OAuth 固定账号" }),
      ).toHaveValue("managed-account"),
    );
    expect(
      screen.getByTestId("codex-official-context-source"),
    ).toHaveTextContent("managed:managed-account");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.codexOfficialAuth).toEqual({
      mode: "managed_oauth",
      accountId: "managed-account",
    });
    const settings = JSON.parse(saved.settingsConfig);
    expect(settings.modelCatalog).toMatchObject(catalog);
    expect(settings.config).toBe(config);
    expect(settings).not.toHaveProperty("codexRouting");
  });

  it("saves the official model menu projection opt-in without rewriting native config", async () => {
    const onSubmit = vi.fn();
    const config = 'model = "native-official-model"\n';
    renderProviderForm({
      providerId: "codex-official",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "OpenAI Official",
        category: "official",
        settingsConfig: {
          auth: { OPENAI_API_KEY: null },
          config,
          modelCatalog: { models: [] },
        },
        meta: {
          codexOfficialAuth: { mode: "desktop_current_login" },
          codexLocalModelMapping: false,
        },
      },
    });

    expect(screen.getByTestId("codex-takeover")).toHaveTextContent("disabled");
    fireEvent.click(
      screen.getByRole("button", { name: "mock-toggle-projection" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.codexLocalModelMapping).toBe(true);
    expect(JSON.parse(saved.settingsConfig)).toMatchObject({
      config,
      modelCatalog: { models: [] },
    });
  });

  it("preserves an explicitly empty official catalog over stale legacy models when switching authentication", async () => {
    const onSubmit = vi.fn();
    const config = 'model = "native-official-model"\n';
    renderProviderForm({
      providerId: "codex-official",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "OpenAI Official",
        category: "official",
        settingsConfig: {
          auth: { OPENAI_API_KEY: null },
          config,
          modelCatalog: { models: [] },
          model_catalog: {
            models: [{ model: "stale-legacy-model" }],
            spawnAgentModels: ["stale-legacy-model"],
          },
        },
        meta: { codexOfficialAuth: { mode: "desktop_current_login" } },
      },
    });

    fireEvent.change(
      await screen.findByRole("combobox", { name: "官方认证方式" }),
      { target: { value: "account_pool" } },
    );
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.codexOfficialAuth).toEqual({ mode: "account_pool" });
    const settings = JSON.parse(saved.settingsConfig);
    expect(settings.modelCatalog).toEqual({ models: [] });
    expect(settings).not.toHaveProperty("model_catalog");
    expect(settings).not.toHaveProperty("codexRouting");
    expect(settings.config).toBe(config);
  });

  it("keeps an unconfigured official catalog absent when switching authentication", async () => {
    const onSubmit = vi.fn();
    const config = 'model = "native-official-model"\n';
    renderProviderForm({
      providerId: "codex-official",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "OpenAI Official",
        category: "official",
        settingsConfig: {
          auth: { OPENAI_API_KEY: null },
          config,
        },
        meta: { codexOfficialAuth: { mode: "desktop_current_login" } },
      },
    });

    fireEvent.change(
      await screen.findByRole("combobox", { name: "官方认证方式" }),
      { target: { value: "account_pool" } },
    );
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.codexOfficialAuth).toEqual({ mode: "account_pool" });
    const settings = JSON.parse(saved.settingsConfig);
    expect(settings).not.toHaveProperty("modelCatalog");
    expect(settings).not.toHaveProperty("codexRouting");
    expect(settings.config).toBe(config);
  });

  it("defaults new Codex providers to model menu projection", async () => {
    renderProviderForm();

    await waitFor(() => {
      expect(screen.getByTestId("codex-takeover")).toHaveTextContent("enabled");
    });
  });

  it("forces a saved maintained preset back to model menu projection", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Zhipu legacy opt-out",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "zhipu"\nmodel = "glm-5.2"\n[model_providers.zhipu]\nbase_url = "https://open.bigmodel.cn/api/coding/paas/v4"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "glm-5.2" }] },
        },
        meta: {
          apiFormat: "openai_responses",
          codexLocalModelMapping: false,
          codexPresetId: "zhipu-glm-cn",
        },
      },
    });

    await waitFor(() => {
      expect(screen.getByTestId("codex-takeover")).toHaveTextContent("enabled");
      expect(
        screen.getByTestId("codex-menu-projection-editability"),
      ).toHaveTextContent("managed");
    });
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].meta.codexLocalModelMapping).toBe(true);
  });

  it("does not scroll when applying the default Codex source preset on mount", async () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });

    renderProviderForm();

    await waitFor(() => {
      expect(screen.getByTestId("codex-api-key")).toBeInTheDocument();
    });
    await new Promise((resolve) => setTimeout(resolve, 20));

    expect(scrollIntoView).not.toHaveBeenCalled();
  });

  it("passes deep-probe receipt leases to the outer save coordinator without persisting them in settings", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Third-party relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "model-a"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "model-a" }] },
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(
      await screen.findByRole("button", { name: "mock-set-probe-receipts" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].protocolProbeReceiptIds).toEqual([
      "receipt-model-a",
    ]);
    expect(
      JSON.parse(onSubmit.mock.calls[0][0].settingsConfig),
    ).not.toHaveProperty("protocolProbeReceiptIds");
  });

  it("keeps deep-probe receipts when advanced mode selects Chat as the final protocol", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Third-party relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "model-a"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "model-a" }] },
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(
      await screen.findByRole("button", { name: "mock-set-probe-receipts" }),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "mock-set-manual-chat" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].protocolProbeReceiptIds).toEqual([
      "receipt-model-a",
    ]);
    expect(onSubmit.mock.calls[0][0].meta).toEqual(
      expect.objectContaining({
        codexProtocolMode: "manual",
        apiFormat: "openai_chat",
      }),
    );
  });

  it("clears legacy manual intent when the user returns a Provider to automatic protocol selection", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Legacy Qwen relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "qwen"\nmodel = "qwen3.8"\n[model_providers.qwen]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "qwen3.8" }] },
        },
        meta: {
          apiFormat: "openai_responses",
          codexProtocolMode: "manual",
          codexProtocolOverrides: { "qwen3.8": "openai_responses" },
        },
      },
    });

    fireEvent.click(
      await screen.findByRole("button", { name: "mock-set-probe-receipts" }),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "mock-set-auto-protocol" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].protocolProbeReceiptIds).toEqual([
      "receipt-model-a",
    ]);
    expect(onSubmit.mock.calls[0][0].meta).not.toHaveProperty(
      "codexProtocolMode",
    );
    expect(onSubmit.mock.calls[0][0].meta).not.toHaveProperty(
      "codexProtocolOverrides",
    );
  });

  it("persists a per-model protocol override in Provider meta", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Third-party relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "model-a"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "model-a" }] },
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(
      await screen.findByRole("button", {
        name: "mock-set-protocol-override",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].meta).toEqual(
      expect.objectContaining({
        codexProtocolOverrides: { "model-a": "openai_chat" },
      }),
    );
    expect(
      JSON.parse(onSubmit.mock.calls[0][0].settingsConfig).modelCatalog
        .models[0],
    ).not.toHaveProperty("apiFormat");
  });

  it("scrolls to Codex provider details after selecting any Codex source preset", async () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });

    renderProviderForm();

    fireEvent.click(screen.getByRole("button", { name: /DeepSeek$/ }));

    await waitFor(() => {
      expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
        "https://api.deepseek.com",
      );
      expect(
        screen.getByTestId("codex-menu-projection-editability"),
      ).toHaveTextContent("managed");
    });
    expect(scrollIntoView).toHaveBeenCalledWith({
      behavior: "smooth",
      block: "start",
    });

    scrollIntoView.mockClear();
    fireEvent.click(screen.getByRole("button", { name: /Zhipu GLM$/ }));

    await waitFor(() => {
      expect(screen.getByTestId("codex-base-url")).toHaveTextContent(
        "https://open.bigmodel.cn/api/v1",
      );
    });
    expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
      "glm-5.4,glm-5.3,glm-5-turbo",
    );
    expect(screen.getByTestId("codex-takeover")).toHaveTextContent("enabled");
    await waitFor(() => {
      expect(scrollIntoView).toHaveBeenCalledWith({
        behavior: "smooth",
        block: "start",
      });
    });
  });

  it("persists catalog metadata without enabling Codex menu mapping", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Native Responses",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "native"\nmodel = "gpt-5.5"\n[model_providers.native]\nbase_url = "https://api.example.com/v1"\nwire_api = "responses"\n',
        },
        meta: {
          apiFormat: "openai_responses",
          codexLocalModelMapping: false,
        },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "mock-set-catalog" }));
    await waitFor(() => {
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent("gpt-5.5");
    });
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => {
      expect(onSubmit).toHaveBeenCalled();
    });
    const payload = onSubmit.mock.calls[0][0];
    const savedSettings = JSON.parse(payload.settingsConfig);
    expect(payload.meta.codexLocalModelMapping).toBe(false);
    expect(savedSettings.modelCatalog.models).toEqual([
      { model: "gpt-5.5", contextWindow: 272000 },
    ]);
  });

  it("retains API-backed automatic readiness in the actual provider submit payload", async () => {
    const protocolCapability = {
      schemaVersion: 1,
      source: "provider_api",
      baseUrl: "https://relay.example/v1",
      upstreamModel: "vendor/wire-model",
      supportedEndpoints: ["openai_chat", "openai_responses"],
      supportsTools: true,
      supportsStreaming: true,
    };
    const onSubmit = vi.fn();
    renderProviderForm({
      providerId: "relay",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "API-backed relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "redacted-test-key" },
          config:
            'model_provider = "relay"\nmodel = "public-model"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: {
            models: [
              {
                model: "public-model",
                upstreamModel: "vendor/wire-model",
                protocolCapability,
              },
              {
                model: "excluded-model",
                upstreamModel: "vendor/wire-model",
                enabled: false,
                protocolCapability,
              },
            ],
          },
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const payload = onSubmit.mock.calls[0][0];
    const saved: Provider = {
      id: "relay",
      ...payload,
      settingsConfig: JSON.parse(payload.settingsConfig),
    };

    expect(saved.settingsConfig.modelCatalog.models).toEqual([
      {
        model: "public-model",
        upstreamModel: "vendor/wire-model",
        protocolCapability,
      },
      {
        model: "excluded-model",
        upstreamModel: "vendor/wire-model",
        enabled: false,
        protocolCapability,
      },
    ]);
    expect(readCodexModelProtocolCapability(saved, "public-model")).toBe(
      "openai_responses",
    );
    expect(
      readCodexModelProtocolCapability(saved, "excluded-model"),
    ).toBeNull();
    expect(createSingleCodexProtocolLabAdapter().requiresProbe(saved, [])).toBe(
      false,
    );
  });

  it.each(["first", "last"])(
    "reserves an excluded public identity before saving dependent references (%s row)",
    async (excludedPosition) => {
      const onSubmit = vi.fn();
      const safeModels = Array.from({ length: 5 }, (_, index) => ({
        model: `safe-${index + 1}`,
      }));
      const excluded: CodexCatalogModel = {
        model: "public-model",
        upstreamModel: "disabled-wire",
        enabled: false,
      };
      const included: CodexCatalogModel[] = [
        ...safeModels,
        { model: "sibling-model", upstreamModel: "public-model" },
      ];
      const models =
        excludedPosition === "first"
          ? [excluded, ...included]
          : [...included, excluded];
      renderProviderForm({
        providerId: "relay",
        showButtons: true,
        submitLabel: "Save",
        onSubmit,
        initialData: {
          name: "Relay",
          category: "custom",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "fixture-only-key" },
            config:
              'model_provider = "relay"\nmodel = "public-model"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
            modelCatalog: { models, spawnAgentModels: ["public-model"] },
            codexApiKeyGroups: [
              {
                id: "group",
                apiKeys: ["fixture-only-group-key"],
                models: ["public-model"],
              },
            ],
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              modelOrder: ["public-model"],
              spawnAgentModels: ["public-model"],
              routes: [
                {
                  id: "self",
                  targetProviderId: "relay",
                  modelSelection: { mode: "include", models: ["public-model"] },
                  aliases: { previous: "public-model" },
                },
              ],
            },
          },
          meta: {
            apiFormat: "openai_responses",
            codexProtocolOverrides: { "public-model": "openai_chat" },
          },
        },
      });

      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
      const payload = onSubmit.mock.calls[0][0];
      const saved = JSON.parse(payload.settingsConfig);
      expect(saved.modelCatalog.models).toEqual(models);
      expect(saved.modelCatalog.spawnAgentModels).toEqual(
        safeModels.map((model) => model.model),
      );
      expect(saved.codexApiKeyGroups[0].models).toEqual([]);
      expect(saved.codexRouting.modelOrder).toEqual([]);
      expect(saved.codexRouting.spawnAgentModels).toEqual([]);
      expect(saved.codexRouting.routes[0].modelSelection).toEqual({
        mode: "include",
        models: [],
      });
      expect(saved.codexRouting.routes[0].enabled).toBe(false);
      expect(saved.codexRouting.routes[0].aliases).toEqual({});
      expect(payload.meta.codexProtocolOverrides).toBeUndefined();
      expect(providerConfigUtils.extractCodexModelName(saved.config)).toBe(
        "safe-1",
      );
    },
  );

  it.each(["fallback", undefined])(
    "uses only a routable default when the saved model has an ambiguous ID (%s)",
    async (fallback) => {
      const onSubmit = vi.fn();
      const models = [
        { model: "GPT-6.2-Sol" },
        { model: "gpt-6.2-sol", enabled: false },
        ...(fallback ? [{ model: fallback }] : []),
      ];
      renderProviderForm({
        showButtons: true,
        submitLabel: "Save",
        onSubmit,
        initialData: {
          name: "Relay",
          category: "custom",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "fixture-only-key" },
            config:
              'model_provider = "relay"\nmodel = "GPT-6.2-Sol"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
            modelCatalog: { models },
          },
          meta: { apiFormat: "openai_responses" },
        },
      });

      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
      const settings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
      expect(settings.modelCatalog.models).toEqual(models);
      expect(providerConfigUtils.extractCodexModelName(settings.config)).toBe(
        fallback,
      );
    },
  );

  it("cleans removed defaults and dependent model references when saving a changed catalog", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      providerId: "relay",
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "Relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "model-a"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: {
            models: [{ model: "model-a" }],
            spawnAgentModels: ["model-a"],
          },
          codexApiKeyGroups: [
            { id: "group", apiKeys: ["sk-group"], models: ["model-a"] },
          ],
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            modelOrder: ["model-a"],
            spawnAgentModels: ["model-a"],
            routes: [
              {
                id: "self",
                targetProviderId: "relay",
                modelSelection: { mode: "include", models: ["model-a"] },
                aliases: { fast: "model-a" },
              },
            ],
          },
        },
        meta: {
          apiFormat: "openai_responses",
          codexProtocolOverrides: { "model-a": "openai_chat" },
        },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "mock-set-catalog" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const payload = onSubmit.mock.calls[0][0];
    const settings = JSON.parse(payload.settingsConfig);
    expect(settings.config).toContain('model = "gpt-5.5"');
    expect(
      settings.modelCatalog.models.map((model: any) => model.model),
    ).toEqual(["gpt-5.5"]);
    expect(settings.modelCatalog.spawnAgentModels).toEqual(["gpt-5.5"]);
    expect(settings.codexRouting.modelOrder).toEqual([]);
    expect(settings.codexRouting.spawnAgentModels).toEqual([]);
    expect(settings.codexRouting.routes[0].modelSelection.models).toEqual([]);
    expect(settings.codexRouting.routes[0].enabled).toBe(false);
    expect(settings.codexRouting.routes[0].aliases).toEqual({});
    expect(settings.codexApiKeyGroups[0].models).toEqual([]);
    expect(payload.meta.codexProtocolOverrides).toBeUndefined();
  });

  it("persists an explicitly empty catalog without reviving the previous default model", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "Empty relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "model-a"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "model-a" }] },
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "mock-clear-catalog" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const settings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(settings.modelCatalog).toEqual({ models: [] });
    expect(
      providerConfigUtils.extractCodexModelName(settings.config),
    ).toBeFalsy();
  });

  it("preserves legacy defaults and references when no catalog was configured", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "Legacy Relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "legacy-model"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
          codexApiKeyGroups: [
            { id: "group", apiKeys: ["sk-group"], models: ["legacy-model"] },
          ],
          codexRouting: {
            enabled: true,
            routes: [{ id: "legacy", match: { models: ["legacy-model"] } }],
          },
        },
        meta: {
          apiFormat: "openai_responses",
          codexProtocolOverrides: { "legacy-model": "openai_chat" },
        },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const payload = onSubmit.mock.calls[0][0];
    const settings = JSON.parse(payload.settingsConfig);
    expect(settings.modelCatalog).toBeUndefined();
    expect(providerConfigUtils.extractCodexModelName(settings.config)).toBe(
      "legacy-model",
    );
    expect(settings.codexApiKeyGroups[0].models).toEqual(["legacy-model"]);
    expect(settings.codexRouting.routes[0].match.models).toEqual([
      "legacy-model",
    ]);
    expect(payload.meta.codexProtocolOverrides).toEqual({
      "legacy-model": "openai_chat",
    });
  });

  it("persists a deliberately emptied catalog even when the original provider had none", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      showButtons: true,
      submitLabel: "Save",
      onSubmit,
      initialData: {
        name: "Legacy Relay",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "relay"\nmodel = "legacy-model"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
        },
        meta: { apiFormat: "openai_responses" },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "mock-clear-catalog" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const settings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(settings.modelCatalog).toEqual({ models: [] });
    expect(
      providerConfigUtils.extractCodexModelName(settings.config),
    ).toBeFalsy();
  });

  it("preserves route targets from other providers and removes their unavailable references", async () => {
    const onSubmit = vi.fn();
    renderProviderForm(
      {
        providerId: "router",
        showButtons: true,
        submitLabel: "Save",
        onSubmit,
        initialData: {
          name: "MultiRouter",
          category: "custom",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "sk-test" },
            config:
              'model_provider = "router"\nmodel = "relay-visible"\n[model_providers.router]\nbase_url = "http://127.0.0.1:15721/v1"\nwire_api = "responses"\n',
            modelCatalog: {
              models: [{ model: "relay-visible", upstreamModel: "wire-model" }],
            },
            codexRouting: {
              schemaVersion: 2,
              enabled: true,
              routes: [
                {
                  id: "target",
                  targetProviderId: "relay",
                  modelSelection: {
                    mode: "include",
                    models: ["wire-model", "removed"],
                  },
                  aliases: {
                    "relay-visible": "wire-model",
                    stale: "removed",
                  },
                },
              ],
            },
          },
          meta: { apiFormat: "openai_responses" },
        },
      },
      {
        relay: {
          id: "relay",
          name: "Relay",
          settingsConfig: {
            model_catalog: {
              models: [
                { model: "target-visible", upstreamModel: "wire-model" },
              ],
            },
          },
        },
      },
    );

    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const settings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(settings.codexRouting.routes[0].modelSelection.models).toEqual([
      "target-visible",
    ]);
    expect(settings.codexRouting.routes[0].aliases).toEqual({
      "relay-visible": "target-visible",
    });
  });

  it("shows the underlying pre-submit diagnostic and leaves the draft unsubmitted", async () => {
    const onSubmit = vi.fn();
    const errorToast = vi.spyOn(toast, "error");
    const wireApi = vi
      .spyOn(providerConfigUtils, "setCodexWireApi")
      .mockImplementationOnce(() => {
        throw new Error("Specific model-catalog diagnostic");
      });
    try {
      renderProviderForm({
        showButtons: true,
        submitLabel: "Save",
        onSubmit,
        initialData: {
          name: "Relay",
          category: "custom",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "sk-test" },
            config:
              'model_provider = "relay"\n[model_providers.relay]\nbase_url = "https://relay.example/v1"\nwire_api = "responses"\n',
            modelCatalog: { models: [{ model: "model-a" }] },
          },
          meta: { apiFormat: "openai_responses" },
        },
      });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() =>
        expect(errorToast).toHaveBeenCalledWith(
          expect.stringContaining("Specific model-catalog diagnostic"),
          expect.any(Object),
        ),
      );
      expect(onSubmit).not.toHaveBeenCalled();
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent("model-a");
    } finally {
      wireApi.mockRestore();
      errorToast.mockRestore();
    }
  });

  it("preserves the complete Sub-Agent V2 document during an ordinary provider save", async () => {
    const onSubmit = vi.fn();
    const subagentV2 = {
      schemaVersion: 2,
      selectionPolicy: "balanced",
      profiles: {
        "deepseek-v4-pro": {
          model: "deepseek-v4-pro",
          enabled: true,
          inputModalities: ["text"],
          questionnaire: {
            taskStrengths: ["complex_debugging"],
            optimization: "quality",
            writeScope: "complex_changes",
            preference: "preferred",
          },
          reasoning: { policy: "fixed", effort: "high" },
        },
      },
    };
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Existing MultiRouter",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "codex_model_router_v2"\nmodel = "deepseek-v4-pro"\n[model_providers.codex_model_router_v2]\nbase_url = "http://127.0.0.1:15721/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "deepseek-v4-pro" }] },
          codexRouting: {
            enabled: true,
            defaultRouteId: "deepseek",
            subagentVersion: "v2",
            subagentV2,
            routes: [],
          },
        },
        meta: {
          apiFormat: "openai_responses",
          codexLocalModelMapping: true,
        },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const savedSettings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(savedSettings.codexRouting.subagentVersion).toBe("v2");
    expect(savedSettings.codexRouting.subagentV2).toEqual(subagentV2);
  });

  it("blocks an ordinary provider save before persistence when reasoning is unknown", async () => {
    const onSubmit = vi.fn();
    codexCandidateApiMocks.validateProviderCandidate.mockRejectedValueOnce(
      new Error("unknown_reasoning_capability_requires_declaration"),
    );
    renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Incomplete MultiRouter",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "codex_model_router_v2"\nmodel = "unknown-model"\n[model_providers.codex_model_router_v2]\nbase_url = "http://127.0.0.1:15721/v1"\nwire_api = "responses"\n',
          modelCatalog: { models: [{ model: "unknown-model" }] },
          codexRouting: {
            enabled: true,
            defaultRouteId: "unknown-route",
            subagentVersion: "v2",
            subagentV2: {
              schemaVersion: 2,
              selectionPolicy: "balanced",
              profiles: {
                "unknown-model": {
                  model: "unknown-model",
                  enabled: true,
                  questionnaire: {
                    taskStrengths: ["repository_exploration"],
                    optimization: "balanced",
                    writeScope: "read_only",
                    preference: "eligible",
                  },
                  reasoning: { policy: "delegated" },
                },
              },
            },
            routes: [],
          },
        },
        meta: {
          apiFormat: "openai_responses",
          codexLocalModelMapping: true,
        },
      },
    });

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => {
      expect(
        codexCandidateApiMocks.validateProviderCandidate,
      ).toHaveBeenCalledTimes(1);
    });
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("persists maintained reasoning capabilities after selecting a built-in provider", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({ showButtons: true, submitLabel: "保存", onSubmit });

    fireEvent.click(screen.getByRole("button", { name: /Zhipu GLM$/ }));
    await waitFor(() => {
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "glm-5.4,glm-5.3,glm-5-turbo",
      );
    });
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    const savedSettings = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(onSubmit.mock.calls[0][0].meta.codexPresetId).toBe("zhipu-glm-cn");
    expect(
      screen.getByTestId("codex-preset-reasoning-models"),
    ).toHaveTextContent("glm-5.4,glm-5.3,glm-5-turbo");
    expect(savedSettings.modelCatalog.models).toHaveLength(3);
    expect(
      savedSettings.modelCatalog.models.map(
        (entry: { model: string }) => entry.model,
      ),
    ).toEqual(["glm-5.4", "glm-5.3", "glm-5-turbo"]);
    expect(savedSettings.modelCatalog.models[0].reasoning).toMatchObject({
      supportedEfforts: ["low", "high", "max"],
      defaultEffort: "max",
      disableAllowed: false,
      upstream: {
        format: "reasoning_object",
        parameter: "reasoning.effort",
      },
      outputFormat: "reasoning",
      source: "builtin",
    });
    expect(savedSettings.modelCatalog.models[1].reasoning).toMatchObject({
      supportedEfforts: ["low", "high", "max"],
      defaultEffort: "max",
      disableAllowed: false,
      upstream: {
        format: "reasoning_object",
        parameter: "reasoning.effort",
      },
      outputFormat: "reasoning",
      source: "builtin",
    });
    expect(savedSettings.modelCatalog.models[2].reasoning).toMatchObject({
      supportedEfforts: ["max"],
      defaultEffort: "max",
      disableAllowed: false,
      outputFormat: "reasoning",
      source: "builtin",
    });
  });

  it("restores the maintained preset baseline when reopening a saved override", async () => {
    renderProviderForm({
      initialData: {
        name: "Zhipu override",
        category: "custom",
        settingsConfig: {
          auth: { OPENAI_API_KEY: "sk-test" },
          config:
            'model_provider = "zhipu"\nmodel = "glm-5.2"\n[model_providers.zhipu]\nbase_url = "https://open.bigmodel.cn/api/coding/paas/v4"\nwire_api = "responses"\n',
          modelCatalog: {
            models: [
              {
                model: "glm-5.2",
                reasoning: {
                  supported: true,
                  supportedEfforts: ["low", "high"],
                  defaultEffort: "high",
                  disableAllowed: false,
                  upstream: {
                    format: "reasoning_object",
                    parameter: "reasoning.effort",
                  },
                  source: "user",
                },
              },
            ],
          },
        },
        meta: {
          apiFormat: "openai_responses",
          codexLocalModelMapping: true,
          codexPresetId: "zhipu-glm-cn",
        },
      },
    });

    await waitFor(() => {
      expect(
        screen.getByTestId("codex-preset-reasoning-models"),
      ).toHaveTextContent("glm-5.4,glm-5.3,glm-5-turbo");
    });
    expect(screen.getByTestId("codex-catalog")).toHaveTextContent("glm-5.2");
  });

  it("persists and restores the Tencent maintained preset identity", async () => {
    const onSubmit = vi.fn();
    const first = renderProviderForm({
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: /Tencent Token Plan Enterprise Pro$/,
      }),
    );
    await waitFor(() => {
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "deepseek-v4-pro-202606",
      );
    });
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalled());

    const saved = onSubmit.mock.calls[0][0];
    expect(saved.meta.codexPresetId).toBe("tencent-token-plan-enterprise-pro");
    expect(JSON.parse(saved.settingsConfig).modelCatalog.models).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          model: "deepseek-v4-pro-202606",
          reasoning: expect.objectContaining({ source: "builtin" }),
        }),
      ]),
    );

    first.unmount();
    renderProviderForm({
      initialData: {
        ...saved,
        settingsConfig: JSON.parse(saved.settingsConfig),
      },
    });
    await waitFor(() => {
      expect(
        screen.getByTestId("codex-preset-reasoning-models"),
      ).toHaveTextContent("deepseek-v4-pro-202606");
      expect(
        screen.getByTestId("codex-menu-projection-editability"),
      ).toHaveTextContent("managed");
    });
  });

  it("clears the maintained preset identity after switching to a custom source", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({ showButtons: true, submitLabel: "保存", onSubmit });
    const presets = within(
      screen.getByText("Custom model source").closest("button")!.parentElement!,
    );

    fireEvent.click(presets.getByRole("button", { name: /Zhipu GLM$/ }));
    await waitFor(() => {
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "glm-5.4,glm-5.3,glm-5-turbo",
      );
    });
    fireEvent.click(
      presets.getByRole("button", { name: "Custom model source" }),
    );
    expect(screen.getByTestId("codex-takeover")).toHaveTextContent("enabled");
    expect(
      screen.getByTestId("codex-menu-projection-editability"),
    ).toHaveTextContent("editable");
    fireEvent.change(screen.getByLabelText("provider.name"), {
      target: { value: "Custom source" },
    });
    const details = within(
      screen.getByRole("region", { name: "codex-provider-details" }),
    );
    fireEvent.click(details.getByRole("button", { name: "mock-set-api-key" }));
    const saveControls = within(
      screen.getByText("保存", { selector: "button" }).parentElement!,
    );
    fireEvent.click(saveControls.getByRole("button", { name: "保存" }));
    const confirmation = within(await screen.findByRole("dialog"));
    fireEvent.click(confirmation.getByRole("button", { name: "仍要保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalled());
    expect(onSubmit.mock.calls[0][0].meta.codexPresetId).toBeUndefined();
    expect(
      screen.getByTestId("codex-preset-reasoning-models"),
    ).toBeEmptyDOMElement();
  });

  it("treats closing the paid probe confirmation as a silent cancellation", async () => {
    const onSubmit = vi.fn().mockRejectedValue(new CodexProviderSetCancelled());
    renderProviderForm({ showButtons: true, submitLabel: "保存", onSubmit });

    fireEvent.click(screen.getByRole("button", { name: /Zhipu GLM$/ }));
    await waitFor(() => {
      expect(screen.getByTestId("codex-catalog")).toHaveTextContent(
        "glm-5.4,glm-5.3,glm-5-turbo",
      );
    });
    fireEvent.click(screen.getByRole("button", { name: "mock-set-api-key" }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(/Operation canceled/)).toBeNull();
    expect(screen.queryByText(/Save result was not confirmed/)).toBeNull();
  });
});

describe("ProviderForm legacy Token Exchange migration", () => {
  it("loads modern TE edit data from the private registry and submits only the public projection", async () => {
    codexCandidateApiMocks.getTeProviderDescriptor.mockResolvedValue({
      providerType: "token-exchange",
      providerId: "te-registered",
      pluginId: "token-exchange",
      protocolVersion: "te-provider.v1",
      sidecarUrl: "http://127.0.0.1:19001",
      healthPath: "/healthz",
      expectedPartnerAic: "registered-partner",
      models: [{ id: "registered-model", name: "Registered Model" }],
    });
    const onSubmit = vi.fn();
    renderProviderForm({
      appId: "openclaw",
      providerId: "te-registered",
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Registered TE",
        meta: { providerType: "token_exchange" },
        settingsConfig: {
          api: "openai-completions",
          baseUrl: "http://127.0.0.1:19001/v1",
          apiKey: "te-provider-placeholder-not-a-secret",
          models: [{ id: "registered-model", name: "Registered Model" }],
        },
      },
    });
    await waitFor(() =>
      expect(
        codexCandidateApiMocks.getTeProviderDescriptor,
      ).toHaveBeenCalledWith("te-registered"),
    );
    await waitFor(() =>
      expect(screen.getByTestId("te-provider-draft-aic")).toHaveTextContent(
        "registered-partner",
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = onSubmit.mock.calls[0][0];
    expect(submitted.teDescriptor.expectedPartnerAic).toBe(
      "registered-partner",
    );
    expect(JSON.parse(submitted.settingsConfig)).not.toHaveProperty(
      "teProvider",
    );
    codexCandidateApiMocks.getTeProviderDescriptor.mockResolvedValue(null);
  });

  it("does not save a modern TE Provider if the private descriptor is unavailable", async () => {
    codexCandidateApiMocks.getTeProviderDescriptor.mockResolvedValueOnce(null);
    const onSubmit = vi.fn();
    renderProviderForm({
      appId: "openclaw",
      providerId: "te-missing",
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Missing descriptor",
        meta: { providerType: "token_exchange" },
        settingsConfig: {
          api: "openai-completions",
          baseUrl: "http://127.0.0.1:9814/v1",
          apiKey: "te-provider-placeholder-not-a-secret",
          models: [{ id: "m", name: "M" }],
        },
      },
    });
    await waitFor(() =>
      expect(
        codexCandidateApiMocks.getTeProviderDescriptor,
      ).toHaveBeenCalledWith("te-missing"),
    );
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("treats a DB descriptor as TE when live OpenClaw settings are unavailable", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      appId: "openclaw",
      providerId: "legacy-te",
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Legacy Token Exchange",
        category: "custom",
        settingsConfig: legacyTeProviderSettings,
      },
    });

    expect(
      await screen.findByTestId("openclaw-provider-fields"),
    ).toBeInTheDocument();
    expect(screen.getByTestId("openclaw-provider-type")).toHaveTextContent(
      "token_exchange",
    );
    expect(
      screen.queryByTestId("provider-json-editor"),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = onSubmit.mock.calls[0][0];
    expect(submitted.meta.providerType).toBe("token_exchange");
    expect(JSON.parse(submitted.settingsConfig)).not.toHaveProperty(
      "teProvider",
    );
    expect(submitted.teDescriptor).toMatchObject({
      providerId: "legacy-te",
      expectedPartnerAic: "partner-aic",
    });
  });

  it("cannot fall back to ordinary JSON save for a legacy descriptor with forbidden fields", async () => {
    const onSubmit = vi.fn();
    renderProviderForm({
      appId: "openclaw",
      providerId: "legacy-te-runtime",
      showButtons: true,
      submitLabel: "保存",
      onSubmit,
      initialData: {
        name: "Legacy Token Exchange with runtime fields",
        settingsConfig: {
          ...legacyTeProviderSettings,
          teProvider: {
            ...legacyTeProviderSettings.teProvider,
            taskId: "runtime-task",
            proxyKey: "secret-proxy-key",
            unknownField: "must-not-persist",
          },
        },
      },
    });

    expect(
      await screen.findByTestId("openclaw-provider-fields"),
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId("provider-json-editor"),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = onSubmit.mock.calls[0][0];
    const persisted = JSON.parse(submitted.settingsConfig);
    expect(submitted.meta.providerType).toBe("token_exchange");
    expect(persisted).not.toHaveProperty("teProvider");
    expect(JSON.stringify(submitted)).not.toContain("secret-proxy-key");
    expect(JSON.stringify(submitted)).not.toContain("runtime-task");
  });

  it("does not classify an ordinary provider without a descriptor as TE", async () => {
    renderProviderForm({
      appId: "openclaw",
      initialData: {
        name: "Ordinary OpenClaw",
        settingsConfig: {
          api: "openai-completions",
          baseUrl: "https://api.example.com/v1",
          apiKey: "ordinary-key",
          models: [{ id: "ordinary-model", name: "Ordinary Model" }],
        },
      },
    });

    expect(
      await screen.findByTestId("openclaw-provider-fields"),
    ).toBeInTheDocument();
    expect(screen.getByTestId("openclaw-provider-type")).toHaveTextContent(
      "ordinary",
    );
    expect(screen.getByTestId("provider-json-editor")).toBeInTheDocument();
  });
});
