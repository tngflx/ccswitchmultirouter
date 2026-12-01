import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { useState, type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { I18nextProvider } from "react-i18next";
import { createLocalizedTestI18n } from "../utils/localizedTestI18n";
import { CodexFormFields } from "@/components/providers/forms/CodexFormFields";
import {
  fetchCodexOauthModels,
  fetchCodexOfficialFallbackModels,
  fetchModelsForConfig,
  type FetchedModel,
} from "@/lib/api/model-fetch";
import type { CodexCatalogModel } from "@/types";

let testI18n: Awaited<ReturnType<typeof createLocalizedTestI18n>>;

vi.mock("@/lib/api/model-fetch", () => ({
  fetchCodexOauthModels: vi.fn(),
  fetchCodexOfficialFallbackModels: vi.fn(),
  fetchModelsForConfig: vi.fn(),
  fetchXaiOauthModels: vi.fn(),
  probeCodexChatForConfig: vi.fn(),
  probeCodexResponsesForConfig: vi.fn(),
  showFetchModelsError: vi.fn(),
}));

vi.mock("@/lib/api/codexSubagentV2", () => ({
  codexSubagentV2Api: {
    resolveModelReasoningCapability: vi.fn(async () => null),
    triggerModelReasoningDetection: vi.fn(),
  },
}));

vi.mock("@/components/ui/form", () => ({
  FormLabel: ({ children }: { children: ReactNode }) => (
    <label>{children}</label>
  ),
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((next) => {
    resolve = next;
  });
  return { promise, resolve };
}

function renderOfficial(
  catalog: CodexCatalogModel[],
  initial: { accountId?: string | null; managed?: boolean } = {},
) {
  let latest = catalog;
  function Harness({
    accountId = "account-a",
    managed = true,
  }: {
    accountId?: string | null;
    managed?: boolean;
  }) {
    const [models, setModels] = useState(catalog);
    return (
      <CodexFormFields
        providerId="codex-official"
        isCanonicalOfficial
        officialAccountId={accountId}
        officialManagedOAuth={managed}
        codexApiKey=""
        onApiKeyChange={vi.fn()}
        category="official"
        shouldShowApiKeyLink={false}
        websiteUrl=""
        shouldShowSpeedTest={false}
        codexBaseUrl=""
        onBaseUrlChange={vi.fn()}
        isFullUrl={false}
        onFullUrlChange={vi.fn()}
        isEndpointModalOpen={false}
        onEndpointModalToggle={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        takeoverEnabled={false}
        onTakeoverEnabledChange={vi.fn()}
        apiFormat="openai_responses"
        onApiFormatChange={vi.fn()}
        codexRouting={{ enabled: false, defaultRouteId: "", routes: [] }}
        speedTestEndpoints={[]}
        customUserAgent=""
        onCustomUserAgentChange={vi.fn()}
        localProxyHeadersOverride=""
        onLocalProxyHeadersOverrideChange={vi.fn()}
        localProxyBodyOverride=""
        onLocalProxyBodyOverrideChange={vi.fn()}
        catalogModels={models}
        onCatalogModelsChange={(next) => {
          latest = next;
          setModels(next);
        }}
      />
    );
  }
  const renderHarness = (source: {
    accountId?: string | null;
    managed?: boolean;
  }) => (
    <I18nextProvider i18n={testI18n}>
      <Harness {...source} />
    </I18nextProvider>
  );
  const view = render(renderHarness(initial));
  return {
    ...view,
    latest: () => latest,
    changeSource: (next: { accountId?: string | null; managed?: boolean }) =>
      view.rerender(renderHarness(next)),
  };
}

beforeEach(async () => {
  testI18n = await createLocalizedTestI18n();
  vi.mocked(fetchCodexOauthModels).mockReset();
  vi.mocked(fetchCodexOfficialFallbackModels).mockReset();
  vi.mocked(fetchModelsForConfig).mockReset();
});

describe("official provider context discovery", () => {
  it("persists manual official model inclusion without changing its identity or overrides", async () => {
    const row: CodexCatalogModel = {
      model: "Visible alias",
      upstreamModel: "wire-model",
      aliases: ["preserved-alias"],
      displayName: "My label",
      contextWindow: "64000",
      enabled: true,
      sortIndex: 7,
      codexUltra: { enabled: true, providerEffort: "max" },
    };
    const view = renderOfficial([row]);
    expect(
      screen.getByText(
        /Refreshes this unsaved provider draft from the selected official account or public directory/i,
      ),
    ).toBeInTheDocument();
    const checkbox = screen.getByRole("checkbox", {
      name: "Enable Visible alias",
    });
    expect(checkbox).toBeChecked();
    fireEvent.click(checkbox);
    await waitFor(() =>
      expect(view.latest()).toEqual([{ ...row, enabled: false }]),
    );
    fireEvent.click(checkbox);
    await waitFor(() =>
      expect(view.latest()).toEqual([{ ...row, enabled: true }]),
    );
    expect(fetchCodexOauthModels).not.toHaveBeenCalled();
  });

  it("selects only the current discovery without deleting rows or reviving a mismatched visible alias", async () => {
    const includedAlias: CodexCatalogModel = {
      model: "Visible alias",
      upstreamModel: "wire-model",
      aliases: ["preserved-alias"],
      displayName: "My alias",
      contextWindow: "64000",
      enabled: false,
      sortIndex: 4,
      codexUltra: { enabled: true, providerEffort: "max" },
    };
    const mismatchedAlias: CodexCatalogModel = {
      model: "other-wire",
      upstreamModel: "unrelated-binding",
      displayName: "My other alias",
      contextWindow: "32000",
      enabled: true,
    };
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      { id: "wire-model", ownedBy: "openai", contextWindow: 128000 },
      { id: "other-wire", ownedBy: "openai", contextWindow: 128000 },
    ]);
    const view = renderOfficial([includedAlias, mismatchedAlias]);
    const selectDiscovered = screen.getByRole("button", {
      name: "Enable only models found in this discovery",
    });
    expect(selectDiscovered).toBeDisabled();
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() => expect(selectDiscovered).toBeEnabled());
    const retainedAlias = view
      .latest()
      .find((row) => row.model === "Visible alias");
    const retainedMismatch = view
      .latest()
      .find((row) => row.model === "other-wire");
    expect(screen.getAllByText("Found in this discovery")).toHaveLength(1);
    fireEvent.click(selectDiscovered);
    await waitFor(() =>
      expect(view.latest()).toEqual([
        { ...retainedAlias, enabled: true },
        { ...retainedMismatch, enabled: false },
      ]),
    );
    expect(view.latest()).toHaveLength(2);
    expect(view.latest()[0]).toMatchObject({ ...includedAlias, enabled: true });
    expect(view.latest()[1]).toMatchObject({
      ...mismatchedAlias,
      enabled: false,
    });
  });

  it("does not offer bulk selection for empty, in-flight, or foreign-account discovery", async () => {
    const pending = deferred<FetchedModel[]>();
    vi.mocked(fetchCodexOauthModels).mockReturnValue(pending.promise);
    const row: CodexCatalogModel = { model: "retained", enabled: true };
    const view = renderOfficial([row]);
    const selectDiscovered = screen.getByRole("button", {
      name: "Enable only models found in this discovery",
    });
    expect(selectDiscovered).toBeDisabled();
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    expect(selectDiscovered).toBeDisabled();
    view.changeSource({ accountId: "account-b" });
    await act(async () =>
      pending.resolve([{ id: "retained", ownedBy: "openai" }]),
    );
    expect(selectDiscovered).toBeDisabled();
    expect(view.latest()).toEqual([row]);
  });
  it("waits for a resolved managed account instead of discovering an implicit backend default", () => {
    renderOfficial([{ model: "retained" }], { accountId: null });
    expect(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    ).toBeDisabled();
    expect(fetchCodexOauthModels).not.toHaveBeenCalled();
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
  });

  it("clears trusted limits and rejects an old completion when the effective account changes", async () => {
    const old = deferred<FetchedModel[]>();
    vi.mocked(fetchCodexOauthModels)
      .mockResolvedValueOnce([
        {
          id: "retained",
          ownedBy: "openai",
          contextWindow: 128000,
          maxContextWindow: 900000,
        },
      ])
      .mockReturnValueOnce(old.promise)
      .mockRejectedValueOnce(new Error("new account unavailable"));
    const view = renderOfficial([
      { model: "retained", contextWindow: "64000" },
    ]);
    const discover = () =>
      screen.getByRole("button", {
        name: /^(Refresh draft catalog|Refreshing draft\.\.\.)$/,
      });
    fireEvent.click(discover());
    await waitFor(() =>
      expect(
        screen.getByRole("option", { name: "Use maximum · 900,000" }),
      ).toBeInTheDocument(),
    );
    fireEvent.click(discover());
    expect(discover()).toBeDisabled();
    view.changeSource({ accountId: "account-b" });
    expect(screen.queryByRole("option", { name: /Use maximum/ })).toBeNull();
    expect(screen.getByLabelText("retained Context window")).toBeDisabled();
    await act(async () =>
      old.resolve([
        {
          id: "stale-model",
          ownedBy: "openai",
          contextWindow: 128000,
          maxContextWindow: 1000000,
        },
      ]),
    );
    expect(view.latest()).toEqual([
      expect.objectContaining({ model: "retained", contextWindow: "64000" }),
    ]);
    expect(screen.queryByRole("group", { name: "stale-model" })).toBeNull();
    fireEvent.click(discover());
    await waitFor(() => expect(discover()).toBeEnabled());
    expect(fetchCodexOauthModels).toHaveBeenLastCalledWith("account-b");
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
    expect(screen.getByLabelText("retained Context window")).toBeDisabled();
  });

  it("uses selected account metadata without persisting discovered defaults as overrides", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      {
        id: "upstream-a",
        ownedBy: "openai",
        contextWindow: 256000,
        maxContextWindow: 900000,
        maxInputTokens: 700000,
        maxOutputTokens: 20000,
      },
      {
        id: "new-model",
        ownedBy: "openai",
        contextWindow: 128000,
        maxContextWindow: 256000,
      },
      { id: "alias-collision", ownedBy: "openai", contextWindow: 128000 },
      { id: " ", ownedBy: "openai", contextWindow: 128000 },
    ]);
    const view = renderOfficial([
      {
        model: "custom-label",
        upstreamModel: "upstream-a",
        contextWindow: "128000",
        enabled: false,
      },
      {
        model: "alias-collision",
        upstreamModel: "other-upstream",
        contextWindow: "64000",
      },
    ]);
    expect(
      screen.getByRole("heading", { name: "Official model context windows" }),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(fetchCodexOauthModels).toHaveBeenCalledWith("account-a"),
    );
    await waitFor(() => expect(view.latest()).toHaveLength(3));
    expect(view.latest()[0]).toMatchObject({
      model: "custom-label",
      contextWindow: "128000",
      enabled: false,
    });
    expect(
      view.latest().find((row) => row.model === "new-model")?.contextWindow ??
        "",
    ).toBe("");
    expect(screen.getByLabelText("custom-label Context window")).toHaveValue(
      "128000",
    );
    expect(
      within(screen.getByRole("group", { name: "custom-label" })).getByRole(
        "option",
        { name: "Use maximum · 900,000" },
      ),
    ).toHaveValue("900000");
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
    expect(fetchModelsForConfig).not.toHaveBeenCalled();
  });

  it("refreshes official discovery capabilities on an existing alias without replacing user context or model choices", async () => {
    const oldReasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: ["high"],
      defaultEffort: "high",
      disableAllowed: false,
      upstream: {
        format: "reasoning_object",
        parameter: "reasoning.effort",
        effortMap: { high: "high" },
      },
      source: "official",
    };
    const discoveredReasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      ...oldReasoning,
      supportedEfforts: ["low", "high", "max"],
      defaultEffort: "max",
      upstream: {
        ...oldReasoning.upstream,
        effortMap: { low: "low", high: "high", max: "max" },
      },
    };
    const discoveredProtocol: NonNullable<
      CodexCatalogModel["protocolCapability"]
    > = {
      schemaVersion: 1,
      source: "provider_api",
      baseUrl: "https://official.example.invalid/v1",
      upstreamModel: "upstream-a",
      supportedEndpoints: ["openai_responses"],
      supportsTools: false,
      supportsStreaming: true,
      supportsToolContinuation: false,
    };
    const catalog: CodexCatalogModel[] = [
      {
        model: "custom-label",
        upstreamModel: "upstream-a",
        displayName: "My preferred model label",
        contextWindow: "128000",
        enabled: false,
        sortIndex: 7,
        aliases: ["my-preserved-alias"],
        canonicalSlug: "old-canonical",
        slug: "old-slug",
        name: "Old upstream name",
        inputModalities: ["text", "image"],
        input_modalities: ["text", "image"],
        supportsImage: true,
        supports_image: true,
        vision: true,
        textOnly: false,
        text_only: false,
        supportsParallelToolCalls: true,
        supports_parallel_tool_calls: true,
        reasoning: oldReasoning,
        codexUltra: { enabled: true, providerEffort: "high" },
      },
      { model: "local-only", contextWindow: "64000", enabled: true },
    ];
    const snapshot = JSON.stringify(catalog);
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      {
        id: "upstream-a",
        ownedBy: "openai",
        displayName: "Changed upstream display name",
        contextWindow: 256000,
        maxContextWindow: 900000,
        canonicalSlug: "current-canonical",
        slug: "current-slug",
        name: "Current upstream name",
        aliases: ["new-upstream-alias"],
        inputModalities: ["text"],
        supportsImage: false,
        supportsParallelToolCalls: false,
        reasoning: discoveredReasoning,
        protocolCapability: discoveredProtocol,
      },
    ]);
    const view = renderOfficial(catalog);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(view.latest()[0].reasoning).toEqual(discoveredReasoning),
    );
    expect(view.latest()[0]).toMatchObject({
      model: "custom-label",
      upstreamModel: "upstream-a",
      displayName: "My preferred model label",
      contextWindow: "128000",
      enabled: false,
      sortIndex: 7,
      aliases: ["my-preserved-alias"],
      canonicalSlug: "current-canonical",
      slug: "current-slug",
      name: "Current upstream name",
      inputModalities: ["text"],
      supportsImage: false,
      textOnly: true,
      supportsParallelToolCalls: false,
      protocolCapability: discoveredProtocol,
      codexUltra: { enabled: true, providerEffort: "high" },
    });
    expect(view.latest().map((row) => row.model)).toEqual([
      "custom-label",
      "local-only",
    ]);
    expect(view.latest()[1]).toMatchObject({ ...catalog[1], enabled: false });
    expect(screen.getByLabelText("custom-label Context window")).toHaveValue(
      "128000",
    );
    expect(
      within(screen.getByRole("group", { name: "custom-label" })).getByRole(
        "option",
        { name: "Use maximum · 900,000" },
      ),
    ).toHaveValue("900000");
    expect(JSON.stringify(catalog)).toBe(snapshot);
  });

  it("disables missing models on a complete account refresh and keeps discovered bindings and exclusions", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([
      { id: "shared-public-id", ownedBy: "openai" },
      { id: "excluded-wire", ownedBy: "openai" },
      { id: "new-model", ownedBy: "openai" },
    ]);
    const view = renderOfficial([
      {
        model: "shared-public-id",
        upstreamModel: "removed-wire",
        displayName: "My alias",
        enabled: true,
      },
      {
        model: "current-alias",
        upstreamModel: "shared-public-id",
        enabled: true,
      },
      { model: "removed-unbound", enabled: true },
      { model: "excluded-wire", enabled: false },
    ]);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(view.latest()).toMatchObject([
        {
          model: "shared-public-id",
          upstreamModel: "removed-wire",
          displayName: "My alias",
          enabled: false,
        },
        {
          model: "current-alias",
          upstreamModel: "shared-public-id",
          enabled: true,
        },
        { model: "removed-unbound", enabled: false },
        { model: "excluded-wire", enabled: false },
        { model: "new-model", enabled: true },
      ]),
    );
  });

  it("hydrates new official capabilities while keeping user reasoning and the last usable discovery after a later failure", async () => {
    const userReasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      schemaVersion: 2,
      supportStatus: "confirmed_supported",
      controlKind: "graded",
      supportedEfforts: ["high"],
      defaultEffort: "high",
      disableAllowed: false,
      upstream: {
        format: "reasoning_object",
        parameter: "reasoning.effort",
        effortMap: { high: "high" },
      },
      source: "user",
    };
    const discoveredReasoning: NonNullable<CodexCatalogModel["reasoning"]> = {
      ...userReasoning,
      supportedEfforts: ["high", "max"],
      defaultEffort: "max",
      upstream: {
        ...userReasoning.upstream,
        effortMap: { high: "high", max: "max" },
      },
      source: "official",
    };
    const discoveredProtocol: NonNullable<
      CodexCatalogModel["protocolCapability"]
    > = {
      schemaVersion: 1,
      source: "provider_api",
      baseUrl: "https://official.example.invalid/v1",
      upstreamModel: "new-model",
      supportedEndpoints: ["openai_responses"],
      supportsTools: true,
    };
    vi.mocked(fetchCodexOauthModels)
      .mockResolvedValueOnce([
        {
          id: "user-wire",
          ownedBy: "openai",
          contextWindow: 256000,
          maxContextWindow: 900000,
          inputModalities: ["text", "image"],
          supportsImage: true,
          supportsParallelToolCalls: true,
          reasoning: discoveredReasoning,
        },
        {
          id: "new-model",
          ownedBy: "openai",
          contextWindow: 512000,
          maxContextWindow: 1050000,
          inputModalities: ["text", "image"],
          supportsImage: true,
          supportsParallelToolCalls: true,
          reasoning: discoveredReasoning,
          protocolCapability: discoveredProtocol,
        },
      ])
      .mockRejectedValueOnce(new Error("account temporarily unavailable"));
    const view = renderOfficial([
      {
        model: "user-alias",
        upstreamModel: "user-wire",
        contextWindow: "64000",
        enabled: false,
        reasoning: userReasoning,
      },
    ]);
    const discover = () =>
      screen.getByRole("button", { name: "Refresh draft catalog" });
    fireEvent.click(discover());
    await waitFor(() =>
      expect(
        view.latest().find((row) => row.model === "new-model")?.reasoning,
      ).toEqual(discoveredReasoning),
    );
    expect(view.latest()[0]).toMatchObject({
      model: "user-alias",
      upstreamModel: "user-wire",
      contextWindow: "64000",
      enabled: false,
      inputModalities: ["text", "image"],
      supportsImage: true,
      supportsParallelToolCalls: true,
      reasoning: userReasoning,
    });
    const added = view.latest().find((row) => row.model === "new-model");
    expect(added).toMatchObject({
      model: "new-model",
      upstreamModel: "new-model",
      inputModalities: ["text", "image"],
      supportsImage: true,
      supportsParallelToolCalls: true,
      reasoning: discoveredReasoning,
      protocolCapability: discoveredProtocol,
    });
    expect(added?.contextWindow ?? "").toBe("");
    const lastUsable = JSON.stringify(view.latest());
    await waitFor(() => expect(discover()).toBeEnabled());
    fireEvent.click(discover());
    await waitFor(() => expect(fetchCodexOauthModels).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(discover()).toBeEnabled());
    expect(JSON.stringify(view.latest())).toBe(lastUsable);
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
  });

  it("uses the public catalog for native or pooled authentication without disabling missing rows", async () => {
    vi.mocked(fetchCodexOfficialFallbackModels).mockResolvedValue([
      {
        id: "public-model",
        ownedBy: "openai",
        contextWindow: 128000,
        maxContextWindow: 1050000,
      },
    ]);
    const view = renderOfficial(
      [{ model: "retained", upstreamModel: "retained-wire", enabled: true }],
      { managed: false },
    );
    expect(
      screen.getByText(
        "Public official model catalog (not account authorization)",
      ),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(view.latest()).toMatchObject([
        { model: "retained", upstreamModel: "retained-wire", enabled: true },
        { model: "public-model" },
      ]),
    );
    expect(fetchCodexOfficialFallbackModels).toHaveBeenCalledOnce();
    expect(fetchCodexOauthModels).not.toHaveBeenCalled();
    const row = within(screen.getByRole("group", { name: "public-model" }));
    expect(
      row.getByText("Directory maximum (unverified for this account)"),
    ).toBeInTheDocument();
    expect(row.queryByRole("option", { name: /Use maximum/ })).toBeNull();
    expect(row.queryByRole("option", { name: "1,000,000" })).toBeNull();
  });

  it("retains the draft when account discovery returns no usable models", async () => {
    vi.mocked(fetchCodexOauthModels).mockResolvedValue([]);
    const view = renderOfficial([
      { model: "retained", upstreamModel: "retained-wire", enabled: true },
    ]);
    const refresh = screen.getByRole("button", {
      name: "Refresh draft catalog",
    });
    fireEvent.click(refresh);
    await waitFor(() => expect(refresh).toBeEnabled());
    expect(view.latest()).toMatchObject([
      { model: "retained", upstreamModel: "retained-wire", enabled: true },
    ]);
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
  });

  it("preserves the catalog on account discovery failure without silently using the public source", async () => {
    vi.mocked(fetchCodexOauthModels).mockRejectedValue(
      new Error("account unavailable"),
    );
    const view = renderOfficial([
      { model: "retained", contextWindow: "128000", enabled: false },
    ]);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Refresh draft catalog" }),
      ).toBeEnabled(),
    );
    expect(view.latest()).toEqual([
      expect.objectContaining({
        model: "retained",
        contextWindow: "128000",
        enabled: false,
      }),
    ]);
    expect(fetchCodexOfficialFallbackModels).not.toHaveBeenCalled();
  });

  it("invalidates an old account result and clears metadata when authentication changes", async () => {
    const old = deferred<FetchedModel[]>();
    vi.mocked(fetchCodexOauthModels).mockReturnValueOnce(old.promise);
    vi.mocked(fetchCodexOfficialFallbackModels).mockResolvedValue([
      { id: "retained", ownedBy: "openai", contextWindow: 128000 },
    ]);
    const view = renderOfficial([{ model: "retained" }]);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    view.changeSource({ managed: false });
    await act(async () =>
      old.resolve([
        { id: "stale-account-model", ownedBy: "openai", contextWindow: 900000 },
      ]),
    );
    expect(view.latest().map((row) => row.model)).toEqual(["retained"]);
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh draft catalog" }),
    );
    await waitFor(() =>
      expect(fetchCodexOfficialFallbackModels).toHaveBeenCalledOnce(),
    );
    await waitFor(() =>
      expect(screen.getByLabelText("retained Context window")).toBeEnabled(),
    );
    view.changeSource({ accountId: "account-b", managed: true });
    expect(screen.getByLabelText("retained Context window")).toBeDisabled();
    expect(view.latest().map((row) => row.model)).toEqual(["retained"]);
  });
});
