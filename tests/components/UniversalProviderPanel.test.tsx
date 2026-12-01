import { QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { UniversalProviderPanel } from "@/components/universal/UniversalProviderPanel";
import type { CodexRoutingProjectionStatus } from "@/lib/api/providers";
import type {
  CodexProviderSetPreview,
  CodexProviderProtocolPreflightOutcome,
  UniversalProviderSetPreview,
} from "@/lib/api/protocol-compatibility";
import { orchestrationProjectionQuery } from "@/lib/query/orchestration";
import { codexMultiRouterProjectionQueryKey } from "@/lib/query/queries";
import type { UniversalProvider } from "@/types";
import type { ComponentProps } from "react";
import { createTestQueryClient } from "../utils/testQueryClient";

const apiMocks = vi.hoisted(() => ({
  getAll: vi.fn().mockResolvedValue({}),
  saveAndSync: vi.fn(),
  upsert: vi.fn(),
  delete: vi.fn(),
  sync: vi.fn(),
  updateTrayMenu: vi.fn().mockResolvedValue(true),
  retryCodexMultiRouterProjection: vi.fn().mockResolvedValue({
    state: "ready",
  }),
}));
const protocolMocks = vi.hoisted(() => ({
  preflight: vi.fn(),
  prepare: vi.fn(),
  commit: vi.fn(),
}));
const callbackOutcome = vi.hoisted(() => ({
  resolved: vi.fn(),
  rejected: vi.fn(),
}));
const formSubmission = vi.hoisted(() => ({
  current: null as UniversalProvider | null,
  isNew: false,
}));
const toastMocks = vi.hoisted(() => ({
  success: vi.fn(),
  warning: vi.fn(),
  error: vi.fn(),
}));

const provider: UniversalProvider = {
  id: "universal-contract",
  name: "Contract Gateway",
  providerType: "newapi",
  baseUrl: "https://gateway.example/v1",
  apiKey: "secret-key",
  apps: { claude: true, codex: true, gemini: true },
  models: { codex: { model: "qwen3.8" } },
};

const preflightOutcome: CodexProviderProtocolPreflightOutcome = {
  provider: {
    id: "universal-codex-universal-contract",
    name: "Contract Gateway",
    settingsConfig: {},
  },
  records: [],
  observations: [],
  receiptIds: ["receipt-qwen"],
  protocolApplied: false,
  adaptationPreview: {
    persistence: "single",
    status: "ready",
    effectiveTransport: "open_ai_responses",
    models: [],
  },
};

function preview(
  codex: CodexProviderSetPreview | null,
): UniversalProviderSetPreview {
  return {
    digest: "universal-digest",
    universalProviderId: provider.id,
    codex,
  };
}

const singlePreview = preview({
  digest: "codex-single",
  sourceProviderId: "universal-codex-universal-contract",
  responsesModels: ["qwen3.8"],
  chatModels: [],
  plan: { kind: "single", transport: "open_ai_responses" },
});

const splitPreview = preview({
  digest: "codex-split",
  sourceProviderId: "universal-codex-universal-contract",
  responsesModels: ["qwen3.8"],
  chatModels: ["deepseek-v4"],
  plan: {
    kind: "split",
    responses_provider_id: "universal-codex-universal-contract--ccsm-responses",
    chat_provider_id: "universal-codex-universal-contract--ccsm-chat",
  },
});

const pendingProjection: CodexRoutingProjectionStatus = {
  schemaVersion: 2,
  routerProviderId: "router-needs-refresh",
  state: "pending",
  dependencyFingerprint: "pending-fingerprint",
  generatedAt: "2026-08-30T00:00:00Z",
  warnings: [],
  routes: [],
  lastErrorCode: "projection_publish_failed",
};

vi.mock("@/lib/api", () => ({
  universalProvidersApi: apiMocks,
  providersApi: {
    updateTrayMenu: apiMocks.updateTrayMenu,
    retryCodexMultiRouterProjection: apiMocks.retryCodexMultiRouterProjection,
  },
}));
vi.mock("@/lib/api/protocol-compatibility", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("@/lib/api/protocol-compatibility")>();
  return {
    ...actual,
    preflightUniversalCodexProtocolCompatibility: protocolMocks.preflight,
    prepareUniversalProviderSet: protocolMocks.prepare,
    commitUniversalProviderSet: protocolMocks.commit,
  };
});
vi.mock("sonner", () => ({ toast: toastMocks }));
vi.mock("@/components/universal/UniversalProviderCard", () => ({
  UniversalProviderCard: ({
    provider,
    onDelete,
  }: {
    provider: UniversalProvider;
    onDelete: (id: string) => void;
  }) => (
    <button type="button" onClick={() => onDelete(provider.id)}>
      Delete {provider.name}
    </button>
  ),
}));
vi.mock("@/components/universal/UniversalProviderFormModal", () => ({
  UniversalProviderFormModal: ({
    onSaveAndSync,
    onSave,
  }: {
    onSaveAndSync: (
      provider: UniversalProvider,
      options: { isNew: boolean },
    ) => void | Promise<void>;
    onSave?: (provider: UniversalProvider) => void | Promise<void>;
  }) => (
    <>
      {onSave ? <span>legacy-save-present</span> : null}
      <button
        type="button"
        onClick={() =>
          Promise.resolve(
            onSaveAndSync(formSubmission.current!, {
              isNew: formSubmission.isNew,
            }),
          ).then(callbackOutcome.resolved, callbackOutcome.rejected)
        }
      >
        invoke-save-and-sync
      </button>
    </>
  ),
}));

describe("UniversalProviderPanel Provider Set persistence", () => {
  let queryClient: ReturnType<typeof createTestQueryClient>;

  function renderPanel(
    props: ComponentProps<typeof UniversalProviderPanel> = {},
  ) {
    return render(
      <QueryClientProvider client={queryClient}>
        <UniversalProviderPanel {...props} />
      </QueryClientProvider>,
    );
  }

  beforeEach(() => {
    vi.clearAllMocks();
    queryClient = createTestQueryClient();
    apiMocks.getAll.mockResolvedValue({});
    protocolMocks.preflight.mockResolvedValue(preflightOutcome);
    protocolMocks.prepare.mockResolvedValue(singlePreview);
    protocolMocks.commit.mockResolvedValue({
      preview: singlePreview,
      codexSnapshot: null,
      status: "committed",
      projectionErrorCode: null,
      projections: [],
    });
    formSubmission.current = provider;
    formSubmission.isNew = false;
  });

  it("submits deletion once and removes the committed row without reloading the list", async () => {
    const other = { ...provider, id: "other", name: "Other Gateway" };
    apiMocks.getAll.mockResolvedValueOnce({ [provider.id]: provider, other });
    let resolveDelete!: (result: boolean) => void;
    apiMocks.delete.mockReturnValueOnce(
      new Promise<boolean>((resolve) => {
        resolveDelete = resolve;
      }),
    );

    renderPanel();
    const deleteRow = await screen.findByRole("button", {
      name: "Delete Contract Gateway",
    });
    fireEvent.click(deleteRow);
    const confirm = within(screen.getByRole("dialog")).getByRole("button", {
      name: /^(delete|删除)$/i,
    });
    fireEvent.click(confirm);
    expect(confirm).toBeDisabled();
    fireEvent.click(confirm);
    expect(apiMocks.delete).toHaveBeenCalledTimes(1);
    expect(apiMocks.delete).toHaveBeenCalledWith(provider.id);
    expect(deleteRow).toBeInTheDocument();

    await act(async () => resolveDelete(true));

    expect(deleteRow).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Delete Other Gateway" }),
    ).toBeInTheDocument();
    expect(apiMocks.getAll).toHaveBeenCalledTimes(1);
  });

  it("keeps the row when deletion is rejected because a child is active", async () => {
    apiMocks.getAll.mockResolvedValueOnce({ [provider.id]: provider });
    apiMocks.delete.mockRejectedValueOnce(new Error("Active child"));

    renderPanel();
    const deleteRow = await screen.findByRole("button", {
      name: "Delete Contract Gateway",
    });
    fireEvent.click(deleteRow);
    fireEvent.click(
      within(screen.getByRole("dialog")).getByRole("button", {
        name: /^(delete|删除)$/i,
      }),
    );

    await waitFor(() => expect(toastMocks.error).toHaveBeenCalledTimes(1));
    expect(deleteRow).toBeInTheDocument();
    expect(apiMocks.getAll).toHaveBeenCalledTimes(1);
  });

  it("saves a new Codex-enabled Universal provider as unverified without deep probing", async () => {
    formSubmission.isNew = true;
    protocolMocks.commit.mockResolvedValueOnce({
      preview: singlePreview,
      codexSnapshot: {
        logicalProvider: {
          id: "committed-universal-codex-source",
          name: "Mixed Gateway",
          settingsConfig: {},
        },
      },
      status: "committed",
      projectionErrorCode: null,
      projections: [],
    });
    const handleCodexProviderSaved = vi.fn();

    renderPanel({ onCodexProviderSaved: handleCodexProviderSaved });
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(protocolMocks.preflight).not.toHaveBeenCalled();
    expect(protocolMocks.prepare).toHaveBeenCalledWith(
      expect.objectContaining({
        meta: expect.objectContaining({
          codexProtocolMode: "manual",
          apiFormat: "openai_responses",
        }),
      }),
      [],
    );
    expect(protocolMocks.commit).toHaveBeenCalledWith(
      expect.objectContaining({
        meta: expect.objectContaining({
          codexProtocolMode: "manual",
          apiFormat: "openai_responses",
        }),
      }),
      [],
      "universal-digest",
      "confirm_manual",
    );
    expect(toastMocks.success).toHaveBeenCalledWith(
      expect.stringContaining("has not been deeply verified"),
    );
    expect(handleCodexProviderSaved).toHaveBeenCalledTimes(1);
    expect(handleCodexProviderSaved).toHaveBeenCalledWith(
      "committed-universal-codex-source",
    );
  });

  it("deep-probes, prepares, and directly commits a Single plan", async () => {
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
    renderPanel();
    expect(screen.queryByText("legacy-save-present")).toBeNull();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );
    expect(protocolMocks.preflight).not.toHaveBeenCalled();
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm test" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(protocolMocks.preflight).toHaveBeenCalledWith(
      provider,
      expect.any(Function),
    );
    expect(protocolMocks.prepare).toHaveBeenCalledWith(provider, [
      "receipt-qwen",
    ]);
    expect(protocolMocks.commit).toHaveBeenCalledWith(
      provider,
      ["receipt-qwen"],
      "universal-digest",
      "accept_auto",
    );
    expect(apiMocks.saveAndSync).not.toHaveBeenCalled();
    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["providers"],
    });
    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["codex-provider-adaptation-summaries"],
    });
    expect(apiMocks.updateTrayMenu).toHaveBeenCalledTimes(1);
  });

  it.each(["ready", "pending"] as const)(
    "updates only the projection cache when a retry returns %s",
    async (state) => {
      protocolMocks.commit.mockResolvedValueOnce({
        preview: singlePreview,
        codexSnapshot: null,
        status: "committed_with_projection_error",
        projectionErrorCode: "codex_provider_set_live_projection_failed",
        projections: [pendingProjection],
      });
      const retryResult: CodexRoutingProjectionStatus = {
        ...pendingProjection,
        state,
        dependencyFingerprint: "retry-fingerprint",
        lastErrorCode: state === "ready" ? null : "projection_publish_failed",
      };
      apiMocks.retryCodexMultiRouterProjection.mockResolvedValueOnce(
        retryResult,
      );

      renderPanel();
      fireEvent.click(
        screen.getByRole("button", { name: "invoke-save-and-sync" }),
      );
      fireEvent.click(
        await screen.findByRole("button", { name: "Confirm test" }),
      );

      await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
      expect(toastMocks.warning).toHaveBeenCalledWith(
        expect.stringContaining("was saved"),
        expect.objectContaining({
          action: expect.objectContaining({ label: "Reproject" }),
        }),
      );
      expect(toastMocks.success).not.toHaveBeenCalled();
      expect(toastMocks.error).not.toHaveBeenCalled();

      const activeKey = orchestrationProjectionQuery.queryKey;
      const routerKey = codexMultiRouterProjectionQueryKey(
        pendingProjection.routerProviderId,
      );
      expect(queryClient.getQueryData(activeKey)).toEqual(pendingProjection);
      expect(queryClient.getQueryData(routerKey)).toEqual(pendingProjection);

      apiMocks.getAll.mockClear();
      apiMocks.updateTrayMenu.mockClear();
      const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
      const cancelQueries = vi.spyOn(queryClient, "cancelQueries");
      const warningOptions = toastMocks.warning.mock.calls[0]?.[1] as {
        action?: { onClick?: () => void | Promise<void> };
      };
      await act(async () => {
        await warningOptions.action?.onClick?.();
      });
      if (state === "ready") {
        await waitFor(() =>
          expect(toastMocks.success).toHaveBeenCalledWith(
            "Current Codex configuration reprojected",
          ),
        );
        expect(toastMocks.error).not.toHaveBeenCalled();
      } else {
        await waitFor(() =>
          expect(toastMocks.error).toHaveBeenCalledWith(
            "Reprojection failed. Try again later.",
          ),
        );
        expect(toastMocks.success).not.toHaveBeenCalled();
      }
      expect(apiMocks.retryCodexMultiRouterProjection).toHaveBeenCalledWith(
        "router-needs-refresh",
      );
      expect(cancelQueries).toHaveBeenCalledTimes(2);
      expect(cancelQueries).toHaveBeenCalledWith({
        queryKey: activeKey,
        exact: true,
      });
      expect(cancelQueries).toHaveBeenCalledWith({
        queryKey: routerKey,
        exact: true,
      });
      expect(queryClient.getQueryData(activeKey)).toEqual(retryResult);
      expect(queryClient.getQueryData(routerKey)).toEqual(retryResult);
      expect(invalidateQueries).not.toHaveBeenCalled();
      expect(apiMocks.getAll).not.toHaveBeenCalled();
      expect(apiMocks.updateTrayMenu).not.toHaveBeenCalled();
      expect(protocolMocks.preflight).toHaveBeenCalledTimes(1);
      expect(protocolMocks.commit).toHaveBeenCalledTimes(1);
    },
  );

  it("reports a saved definition when a connected app fails to sync", async () => {
    protocolMocks.commit.mockResolvedValueOnce({
      preview: singlePreview,
      status: "committed_with_projection_error",
      projectionErrorCode: "universal_provider_live_projection_failed",
      projections: [],
    });

    renderPanel();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm test" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(toastMocks.warning).toHaveBeenCalledWith(
      "The universal provider was saved, but one or more connected apps could not be synced.",
      undefined,
    );
    expect(toastMocks.success).not.toHaveBeenCalled();
    expect(toastMocks.error).not.toHaveBeenCalled();
  });

  it("keeps advanced manual protocol separate from automatic probing", async () => {
    const manualProvider: UniversalProvider = {
      ...provider,
      meta: {
        codexProtocolMode: "manual",
        apiFormat: "openai_chat",
      },
    };
    formSubmission.current = manualProvider;
    protocolMocks.prepare.mockResolvedValueOnce(singlePreview);

    renderPanel();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(protocolMocks.preflight).not.toHaveBeenCalled();
    expect(protocolMocks.prepare).toHaveBeenCalledWith(manualProvider, []);
    expect(protocolMocks.commit).toHaveBeenCalledWith(
      expect.objectContaining({
        meta: expect.objectContaining({ codexProtocolMode: "manual" }),
      }),
      expect.any(Array),
      "universal-digest",
      "confirm_manual",
    );
  });

  it("commits an automatic Split without a second split confirmation", async () => {
    protocolMocks.prepare.mockResolvedValueOnce(splitPreview);

    renderPanel();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm test" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(protocolMocks.commit).toHaveBeenCalledTimes(1);
    expect(protocolMocks.commit).toHaveBeenCalledWith(
      provider,
      ["receipt-qwen"],
      "universal-digest",
      "accept_auto",
    );
    expect(
      screen.queryByRole("button", { name: "Confirm split" }),
    ).not.toBeInTheDocument();
    expect(apiMocks.saveAndSync).not.toHaveBeenCalled();
  });

  it("keeps Blocked plans unsaved and lets the form return for adjustment", async () => {
    const blockedPreview = preview({
      digest: "codex-blocked",
      sourceProviderId: "universal-codex-universal-contract",
      responsesModels: [],
      chatModels: [],
      plan: {
        kind: "blocked",
        models: [
          {
            model: "qwen3.8",
            upstreamModel: "qwen3.8",
            reason: "probe_not_verified",
          },
        ],
      },
    });
    protocolMocks.prepare.mockResolvedValueOnce(blockedPreview);

    renderPanel();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm test" }),
    );

    const dialog = await screen.findByRole("dialog", {
      name: "Cannot save yet",
    });
    expect(protocolMocks.commit).not.toHaveBeenCalled();
    fireEvent.click(
      within(dialog).getByRole("button", { name: "Back to adjust models" }),
    );

    await waitFor(() => expect(callbackOutcome.rejected).toHaveBeenCalled());
    expect(apiMocks.saveAndSync).not.toHaveBeenCalled();
  });

  it("keeps a failed probe visible and retries without losing the pending save", async () => {
    protocolMocks.preflight.mockRejectedValueOnce(
      new Error("database failure"),
    );

    renderPanel();
    fireEvent.click(
      screen.getByRole("button", { name: "invoke-save-and-sync" }),
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Confirm test" }),
    );

    const dialog = await screen.findByRole("dialog", {
      name: "Codex deep compatibility probe",
    });
    expect(within(dialog).getByRole("alert")).toHaveTextContent(
      "database failure",
    );
    expect(callbackOutcome.rejected).not.toHaveBeenCalled();

    fireEvent.click(
      within(dialog).getByRole("button", { name: "Probe again" }),
    );

    await waitFor(() => expect(callbackOutcome.resolved).toHaveBeenCalled());
    expect(protocolMocks.preflight).toHaveBeenCalledTimes(2);
    expect(toastMocks.error).not.toHaveBeenCalled();
    expect(apiMocks.saveAndSync).not.toHaveBeenCalled();
  });
});
