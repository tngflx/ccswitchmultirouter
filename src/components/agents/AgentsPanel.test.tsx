import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AgentsPanel } from "./AgentsPanel";
import { OrchestrationSummaryCard } from "./OrchestrationSummaryCard";
import i18n from "i18next";
import english from "@/i18n/locales/en.json";
import type { CodexRoutingProjectionStatus } from "@/lib/api/providers";
import { captureCodexProjectionQueries } from "@/lib/query/orchestration";
import { codexMultiRouterProjectionQueryKey } from "@/lib/query/queries";

const orchestrationMocks = vi.hoisted(() => ({
  getSettings: vi.fn(),
  saveSettings: vi.fn(),
  listRuns: vi.fn(),
  cancelRun: vi.fn(),
}));

const providerMocks = vi.hoisted(() => ({
  getAll: vi.fn(),
  inspectActiveCodexMultiRouterProjection: vi.fn(),
  retryCodexMultiRouterProjection: vi.fn(),
}));

vi.mock("@/lib/api", () => ({
  orchestrationApi: orchestrationMocks,
  providersApi: providerMocks,
}));

const readyProjection: CodexRoutingProjectionStatus = {
  schemaVersion: 1,
  routerProviderId: "router",
  state: "ready",
  dependencyFingerprint: "published",
  generatedAt: "2026-08-21T00:00:00Z",
  warnings: [],
  routes: [],
};

function renderPanel(showSummary = false) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  render(
    <QueryClientProvider client={client}>
      {showSummary && <OrchestrationSummaryCard onOpen={vi.fn()} />}
      <AgentsPanel onOpenChange={vi.fn()} />
    </QueryClientProvider>,
  );
  return client;
}

describe("AgentsPanel orchestration profile editor", () => {
  beforeEach(async () => {
    i18n.addResourceBundle("en", "translation", english);
    await i18n.changeLanguage("en");
    vi.clearAllMocks();
    providerMocks.inspectActiveCodexMultiRouterProjection.mockResolvedValue(
      null,
    );
    orchestrationMocks.getSettings.mockResolvedValue({
      enabled: false,
      profiles: [],
      defaultModeByApp: { claude: "direct", codex: "direct" },
    });
    orchestrationMocks.listRuns.mockResolvedValue([]);
    orchestrationMocks.saveSettings.mockImplementation(async (settings) => ({
      settings,
      codexProjection: null,
      publicationError: null,
    }));
  });
  it("saves a new disabled draft without implicitly enabling routing", async () => {
    orchestrationMocks.getSettings.mockResolvedValue({
      enabled: false,
      profiles: [],
      defaultModeByApp: { claude: "direct", codex: "direct" },
    });
    orchestrationMocks.listRuns.mockResolvedValue([]);
    orchestrationMocks.saveSettings.mockImplementation(async (settings) => ({
      settings,
      codexProjection: null,
      publicationError: null,
    }));
    providerMocks.getAll.mockImplementation(async (appType: string) =>
      appType === "claude"
        ? {
            "claude-official": {
              id: "claude-official",
              name: "Claude Official",
              settingsConfig: {},
              category: "official",
              sortIndex: 0,
            },
          }
        : {
            sublyx: {
              id: "sublyx",
              name: "Sublyx",
              settingsConfig: {
                modelCatalog: { models: [{ model: "gpt-6.1-sol-sublyx" }] },
              },
              category: "custom",
              sortIndex: 0,
            },
          },
    );

    renderPanel();
    await screen.findByText("Multimodel orchestration");

    fireEvent.click(screen.getByTitle("Add profile"));
    const orchestratorModel = await screen.findByLabelText(
      "Orchestrator model ID",
    );
    fireEvent.change(orchestratorModel, {
      target: { value: "claude-sonnet-4-20250514" },
    });

    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          enabled: false,
          profiles: [
            expect.objectContaining({
              enabled: false,
              orchestrator: expect.objectContaining({
                model: "claude-sonnet-4-20250514",
              }),
            }),
          ],
        }),
      ),
    );
    expect(
      orchestrationMocks.saveSettings.mock.calls[0][0].activeProfileId,
    ).toBeUndefined();
  });

  it("keeps an authoritative empty catalog closed and does not select router providers", async () => {
    providerMocks.getAll.mockImplementation(async (app: string) =>
      app === "claude"
        ? {
            planner: {
              id: "planner",
              name: "Planner",
              settingsConfig: { env: { ANTHROPIC_MODEL: "planner-model" } },
            },
          }
        : {
            router: {
              id: "router",
              name: "A Router",
              settingsConfig: {
                codexRouting: { schemaVersion: 2, enabled: true },
              },
            },
            worker: {
              id: "worker",
              name: "Worker",
              settingsConfig: {
                modelCatalog: {
                  models: [{ model: "excluded", enabled: false }],
                },
                model_catalog: { models: [{ model: "stale" }] },
                model: "fallback",
              },
            },
          },
    );
    renderPanel();
    await screen.findByText("Multimodel orchestration");
    fireEvent.click(screen.getByTitle("Add profile"));
    expect(screen.getByLabelText("Worker model ID")).toBeDisabled();
    // Empty authoritative inventories cannot route, but must not prevent
    // persisting an incomplete, disabled draft.
    expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();
    fireEvent.click(screen.getByLabelText("Profile enabled"));
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(screen.queryByText("A Router")).not.toBeInTheDocument();
    expect(screen.queryByText("excluded")).not.toBeInTheDocument();
    expect(screen.queryByText("stale")).not.toBeInTheDocument();
  });

  it("retries publication without saving or discarding an unsaved draft", async () => {
    providerMocks.getAll.mockImplementation(async (app: string) => ({
      source: { id: "source", name: app, settingsConfig: { model: "model" } },
    }));
    orchestrationMocks.saveSettings.mockImplementation(async (settings) => ({
      settings,
      codexProjection: null,
      publicationError: "projection_publish_failed",
    }));
    providerMocks.retryCodexMultiRouterProjection.mockResolvedValue(
      readyProjection,
    );
    const client = renderPanel();
    await screen.findByText("Multimodel orchestration");
    fireEvent.click(screen.getByTitle("Add profile"));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(
      await screen.findByRole("button", { name: "Retry publication" }),
    ).toBeInTheDocument();
    const displayName = screen.getByLabelText("Display name");
    fireEvent.change(displayName, { target: { value: "Unsaved name" } });
    fireEvent.click(screen.getByRole("button", { name: "Retry publication" }));
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Retry publication" }),
      ).toBeNull(),
    );
    expect(providerMocks.retryCodexMultiRouterProjection.mock.calls).toEqual([
      [],
    ]);
    expect(orchestrationMocks.saveSettings).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText("Display name")).toHaveValue("Unsaved name");
    expect(
      client.getQueryData(
        codexMultiRouterProjectionQueryKey(readyProjection.routerProviderId),
      ),
    ).toEqual(readyProjection);
  });

  it("clears the retry action when a Status refresh confirms publication", async () => {
    mockExistingProfiles();
    providerMocks.inspectActiveCodexMultiRouterProjection.mockResolvedValue({
      ...readyProjection,
      state: "pending",
    });
    const client = renderPanel(true);
    const summary = within(screen.getByTestId("orchestration-summary-card"));
    await summary.findByText(english.orchestration.mainPagePending);
    const retry = await screen.findByRole("button", {
      name: "Retry publication",
    });
    fireEvent.change(screen.getByLabelText("Display name"), {
      target: { value: "Unsaved name" },
    });
    const projectionReads =
      providerMocks.inspectActiveCodexMultiRouterProjection.mock.calls.length;

    await act(async () => {
      await captureCodexProjectionQueries(client).applyActiveProjection(
        readyProjection,
      );
    });

    expect(await summary.findByText("Published")).toBeInTheDocument();
    await waitFor(() => expect(retry).not.toBeInTheDocument());
    expect(screen.getByLabelText("Display name")).toHaveValue("Unsaved name");
    expect(
      providerMocks.inspectActiveCodexMultiRouterProjection,
    ).toHaveBeenCalledTimes(projectionReads);
    expect(
      providerMocks.retryCodexMultiRouterProjection,
    ).not.toHaveBeenCalled();
  });

  function settingsWithProfiles() {
    const role = {
      appType: "codex",
      providerId: "source",
      model: "model",
    };
    return {
      enabled: true,
      activeProfileId: "primary",
      defaultModeByApp: { claude: "direct", codex: "orchestrated" },
      profiles: ["primary", "secondary"].map((id) => ({
        id,
        displayName: id,
        enabled: true,
        scope: "all",
        orchestrator: role,
        worker: role,
        budget: {
          maxRounds: 2,
          maxWorkerCalls: 2,
          maxParallelWorkers: 1,
          timeoutSeconds: 300,
          maxOutputTokens: 8192,
        },
        approvalPolicy: "client",
        failureFallback: "fail_closed",
        workerGuidance: "",
      })),
    };
  }

  function mockExistingProfiles() {
    orchestrationMocks.getSettings.mockResolvedValue(settingsWithProfiles());
    providerMocks.getAll.mockResolvedValue({
      source: {
        id: "source",
        name: "Source",
        settingsConfig: { modelCatalog: { models: ["model"] } },
      },
    });
  }

  it("updates the mounted summary from the verified publication reply", async () => {
    mockExistingProfiles();
    providerMocks.inspectActiveCodexMultiRouterProjection.mockResolvedValue({
      state: "pending",
    });
    orchestrationMocks.saveSettings.mockImplementation(async (settings) => ({
      settings,
      codexProjection: readyProjection,
      publicationError: null,
    }));
    const client = renderPanel(true);
    const summary = within(screen.getByTestId("orchestration-summary-card"));
    await summary.findByText(english.orchestration.mainPagePending);
    await screen.findByRole("button", { name: "Save" });
    const projectionReads =
      providerMocks.inspectActiveCodexMultiRouterProjection.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await summary.findByText("Published")).toBeInTheDocument();
    expect(
      client.getQueryData(
        codexMultiRouterProjectionQueryKey(readyProjection.routerProviderId),
      ),
    ).toEqual(readyProjection);
    expect(orchestrationMocks.getSettings).toHaveBeenCalledTimes(1);
    expect(
      providerMocks.inspectActiveCodexMultiRouterProjection,
    ).toHaveBeenCalledTimes(projectionReads);
  });

  it.each([
    { action: "refresh", accepted: null, status: "verified" },
    { action: "cancel", accepted: true, status: "cancelled" },
    { action: "cancel too late", accepted: false, status: "verified" },
  ])(
    "preserves the unsaved profile on run $action",
    async ({ accepted, status }) => {
      mockExistingProfiles();
      const run = {
        id: "run-1",
        profileId: "primary",
        appType: "codex",
        sessionId: "session-1",
        startedAt: 1,
        events: [],
      };
      orchestrationMocks.listRuns
        .mockResolvedValueOnce([{ ...run, status: "running" }])
        .mockResolvedValueOnce([{ ...run, status, finishedAt: 2 }]);
      orchestrationMocks.cancelRun.mockResolvedValue(accepted);

      renderPanel();
      fireEvent.click(await screen.findByRole("button", { name: /secondary/ }));
      fireEvent.change(screen.getByLabelText("Worker guidance"), {
        target: { value: "Unsaved guidance for the second profile" },
      });
      const providerReads = providerMocks.getAll.mock.calls.length;

      fireEvent.click(
        accepted === null
          ? screen.getByTitle("Refresh runs")
          : screen.getByRole("button", { name: "Cancel" }),
      );

      expect(await screen.findByText(status)).toBeInTheDocument();
      expect(screen.getByLabelText("Worker guidance")).toHaveValue(
        "Unsaved guidance for the second profile",
      );
      expect(orchestrationMocks.listRuns).toHaveBeenCalledTimes(2);
      expect(providerMocks.getAll).toHaveBeenCalledTimes(providerReads);
      expect(orchestrationMocks.saveSettings).not.toHaveBeenCalled();
      if (accepted === null) {
        expect(orchestrationMocks.cancelRun).not.toHaveBeenCalled();
      } else {
        expect(orchestrationMocks.cancelRun).toHaveBeenCalledTimes(1);
        expect(orchestrationMocks.cancelRun).toHaveBeenCalledWith(run.id);
      }
    },
  );

  it("does not activate a profile just by browsing it", async () => {
    mockExistingProfiles();
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: /secondary/ }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({ activeProfileId: "primary" }),
      ),
    );
  });

  it("preserves the active profile and default modes when adding a draft", async () => {
    mockExistingProfiles();
    renderPanel();
    await screen.findByText("Multimodel orchestration");
    fireEvent.click(screen.getByTitle("Add profile"));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          activeProfileId: "primary",
          defaultModeByApp: { claude: "direct", codex: "orchestrated" },
          profiles: expect.arrayContaining([
            expect.objectContaining({ enabled: false }),
          ]),
        }),
      ),
    );
  });

  it("preserves the active profile when deleting another profile", async () => {
    const settings = settingsWithProfiles();
    settings.activeProfileId = "secondary";
    orchestrationMocks.getSettings.mockResolvedValue(settings);
    providerMocks.getAll.mockResolvedValue({
      source: {
        id: "source",
        name: "Source",
        settingsConfig: { model: "model" },
      },
    });
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: /primary/ }));
    fireEvent.click(screen.getByTitle("Delete profile"));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({ activeProfileId: "secondary" }),
      ),
    );
  });

  it("can delete the last profile and return default routing to direct", async () => {
    mockExistingProfiles();
    const settings = settingsWithProfiles();
    settings.profiles = settings.profiles.slice(0, 1);
    orchestrationMocks.getSettings.mockResolvedValue(settings);
    renderPanel();
    await screen.findByText("Multimodel orchestration");
    fireEvent.click(screen.getByTitle("Delete profile"));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          activeProfileId: undefined,
          profiles: [],
          defaultModeByApp: { claude: "direct", codex: "direct" },
        }),
      ),
    );
  });

  it("can save incomplete disabled drafts without any providers", async () => {
    providerMocks.getAll.mockResolvedValue({});
    renderPanel();
    await screen.findByText("Multimodel orchestration");
    fireEvent.click(screen.getByTitle("Add profile"));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          enabled: false,
          profiles: [
            expect.objectContaining({
              enabled: false,
              worker: { appType: "codex", providerId: "", model: "" },
            }),
          ],
        }),
      ),
    );
  });

  it("changes the active profile only through the explicit default-profile action", async () => {
    mockExistingProfiles();
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: /secondary/ }));
    fireEvent.click(
      screen.getByRole("button", { name: "Use as default profile" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(orchestrationMocks.saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          activeProfileId: "secondary",
          defaultModeByApp: { claude: "direct", codex: "orchestrated" },
        }),
      ),
    );
  });
});
