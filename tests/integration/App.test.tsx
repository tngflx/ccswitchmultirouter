import { Suspense, type ComponentType } from "react";
import {
  matchQuery,
  QueryClient,
  QueryClientProvider,
  type QueryKey,
} from "@tanstack/react-query";
import {
  act,
  cleanup,
  render,
  screen,
  waitFor,
  within,
  fireEvent,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  describe,
  it,
  expect,
  beforeAll,
  beforeEach,
  afterEach,
  vi,
} from "vitest";
import { http, HttpResponse } from "msw";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { providersApi } from "@/lib/api/providers";
import { orchestrationProjectionQuery } from "@/lib/query/orchestration";
import { codexMultiRouterProjectionQueryKey } from "@/lib/query/queries";
import {
  resetProviderState,
  setCurrentProviderId,
  setLiveProviderIds,
  setProviders,
  setSettings,
} from "../msw/state";
import { server } from "../msw/server";
import { emitTauriEvent } from "../msw/tauriMocks";

const toastSuccessMock = vi.fn();
const toastErrorMock = vi.fn();
const toastWarningMock = vi.fn();
const skillsPanelMocks = vi.hoisted(() => ({
  checkUpdates: vi.fn(),
  openDiscovery: vi.fn(),
}));

vi.mock("sonner", () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccessMock(...args),
    error: (...args: unknown[]) => toastErrorMock(...args),
    warning: (...args: unknown[]) => toastWarningMock(...args),
    info: vi.fn(),
  },
}));

vi.mock("@/components/providers/ProviderList", () => ({
  ProviderList: ({
    providers,
    currentProviderId,
    isLoading,
    onSwitch,
    onEdit,
    onDelete,
    onDuplicate,
    onConfigureUsage,
    onOpenWebsite,
    onCreate,
    onStartCodexMultiRouterWizard,
    onRemoveFromConfig,
  }: any) => (
    <div>
      <div data-testid="provider-list" aria-busy={isLoading}>
        {JSON.stringify(providers)}
      </div>
      <div data-testid="current-provider">{currentProviderId}</div>
      <button onClick={() => onSwitch(providers[currentProviderId])}>
        switch
      </button>
      <button onClick={() => onEdit(providers[currentProviderId])}>edit</button>
      {Object.values(providers).map((provider: any) => (
        <button key={provider.id} onClick={() => onDelete(provider)}>
          delete {provider.id}
        </button>
      ))}
      <button onClick={() => onDuplicate(providers[currentProviderId])}>
        duplicate
      </button>
      <button onClick={() => onConfigureUsage(providers[currentProviderId])}>
        usage
      </button>
      <button onClick={() => onOpenWebsite("https://example.com")}>
        open-website
      </button>
      <button onClick={() => onCreate?.()}>create</button>
      {onRemoveFromConfig ? (
        <button
          onClick={() => onRemoveFromConfig(providers[currentProviderId])}
        >
          remove-from-config
        </button>
      ) : null}
      {onStartCodexMultiRouterWizard ? (
        <button onClick={() => onStartCodexMultiRouterWizard()}>
          open-multirouter-entry
        </button>
      ) : null}
    </div>
  ),
}));

vi.mock("@/components/providers/AddProviderDialog", () => ({
  AddProviderDialog: ({
    open,
    onOpenChange,
    onCodexProviderSaved,
    onSubmit,
    appId,
  }: any) =>
    open ? (
      <div data-testid="add-provider-dialog">
        <button
          onClick={async () => {
            const savedProvider = await onSubmit({
              name: `New ${appId} Provider`,
              settingsConfig: {},
              category: "custom",
              sortIndex: 99,
            });
            if (appId === "codex") onCodexProviderSaved?.(savedProvider.id);
            onOpenChange(false);
          }}
        >
          confirm-add
        </button>
        <button onClick={() => onOpenChange(false)}>close-add</button>
      </div>
    ) : null,
}));

vi.mock("@/components/providers/EditProviderDialog", () => ({
  EditProviderDialog: ({ open, provider, onSubmit, onOpenChange }: any) =>
    open ? (
      <div data-testid="edit-provider-dialog">
        <button
          onClick={() =>
            onSubmit({
              provider: {
                ...provider,
                name: `${provider.name}-edited`,
              },
              originalId: provider.id,
            })
          }
        >
          confirm-edit
        </button>
        <button onClick={() => onOpenChange(false)}>close-edit</button>
      </div>
    ) : null,
}));

vi.mock("@/components/agents/AgentsPanel", () => ({
  AgentsPanel: ({ onOpenChange }: any) => (
    <div data-testid="orchestration-profiles-panel">
      <span>Multimodel orchestration</span>
      <button onClick={() => onOpenChange?.(false)}>
        close-orchestration-profiles
      </button>
    </div>
  ),
}));

vi.mock("@/components/codex/CodexRouterWorkspacePage", async () => {
  const actual = await vi.importActual<any>(
    "@/components/codex/CodexRouterWorkspacePage",
  );
  return {
    ...actual,
    CodexRouterWorkspacePage: ({
      initialProviderId,
      initialTab,
      onRuntimeReady,
      onOpenCockpitDashboard,
      onEditProvider,
      providers,
    }: any) => (
      <div
        data-testid="codex-router-workspace"
        data-runtime-ready-wired={String(Boolean(onRuntimeReady))}
      >
        <span data-testid="codex-router-target">{initialProviderId}</span>
        <span data-testid="codex-router-tab">{initialTab}</span>
        <button onClick={onOpenCockpitDashboard}>open-workspace-cockpit</button>
        {Object.values(providers ?? {}).find(
          (provider: any) => provider.category !== "aggregator",
        ) ? (
          <button
            onClick={() =>
              onEditProvider(
                Object.values(providers).find(
                  (provider: any) => provider.category !== "aggregator",
                ),
              )
            }
          >
            edit-workspace-provider
          </button>
        ) : null}
      </div>
    ),
  };
});

vi.mock("@/components/codex/CodexUsagePage", () => ({
  CodexUsagePage: () => <div data-testid="codex-usage-page" />,
}));

vi.mock("@/components/codex/CodexMultiRouterWizard", () => ({
  CodexMultiRouterWizard: ({
    open,
    mode,
    planId,
    newlyCreatedProviderIds,
    onOpenChange,
    onCreateProvider,
    onOpenProviderConfig,
    onOpenHistoryRepair,
    providers,
  }: any) =>
    open ? (
      <div
        data-testid="codex-multirouter-wizard"
        data-mode={mode}
        data-plan-id={planId ?? ""}
        data-new-provider-ids={(newlyCreatedProviderIds ?? []).join(",")}
      >
        <button onClick={() => onOpenChange(false)}>close-wizard</button>
        <button onClick={() => onCreateProvider?.()}>add-provider</button>
        <button
          onClick={() =>
            onOpenProviderConfig?.(Object.values(providers ?? {})[0])
          }
        >
          edit-wizard-provider
        </button>
        <button onClick={() => onOpenHistoryRepair?.()}>
          open-history-repair
        </button>
      </div>
    ) : null,
}));

vi.mock("@/components/sessions/SessionManagerPage", () => ({
  SessionManagerPage: ({
    appId,
    initialCodexHistoryRepair,
    onInitialCodexHistoryRepairConsumed,
  }: any) => (
    <div
      data-testid="session-manager-page"
      data-app-id={appId}
      data-initial-history-repair={String(Boolean(initialCodexHistoryRepair))}
    >
      <button onClick={() => onInitialCodexHistoryRepairConsumed?.()}>
        consume-history-repair
      </button>
    </div>
  ),
}));

vi.mock("@/components/UsageScriptModal", () => ({
  default: ({ isOpen, provider, onSave, onClose }: any) =>
    isOpen ? (
      <div data-testid="usage-modal">
        <span data-testid="usage-provider">{provider?.id}</span>
        <button onClick={() => onSave("script-code")}>save-script</button>
        <button onClick={() => onClose()}>close-usage</button>
      </div>
    ) : null,
}));

vi.mock("@/components/ConfirmDialog", () => ({
  ConfirmDialog: ({ isOpen, onConfirm, onCancel }: any) =>
    isOpen ? (
      <div data-testid="confirm-dialog">
        <button onClick={() => onConfirm()}>confirm-delete</button>
        <button onClick={() => onCancel()}>cancel-delete</button>
      </div>
    ) : null,
}));

vi.mock("@/components/AppSwitcher", () => ({
  AppSwitcher: ({ activeApp, onSwitch }: any) => (
    <div data-testid="app-switcher">
      <span>{activeApp}</span>
      <button onClick={() => onSwitch("claude")}>switch-claude</button>
      <button onClick={() => onSwitch("codex")}>switch-codex</button>
      <button onClick={() => onSwitch("openclaw")}>switch-openclaw</button>
      <button onClick={() => onSwitch("pi")}>switch-pi</button>
    </div>
  ),
}));

vi.mock("@/components/skills/UnifiedSkillsPanel", async () => {
  const React = await import("react");
  const MockUnifiedSkillsPanel = React.forwardRef(
    ({ onCheckUpdatesStateChange }: any, ref) => {
      React.useEffect(() => {
        onCheckUpdatesStateChange?.({ isChecking: false, hasSkills: true });
        return () =>
          onCheckUpdatesStateChange?.({
            isChecking: false,
            hasSkills: false,
          });
      }, [onCheckUpdatesStateChange]);
      React.useImperativeHandle(ref, () => ({
        openDiscovery: skillsPanelMocks.openDiscovery,
        openImport: vi.fn(),
        openInstallFromZip: vi.fn(),
        openRestoreFromBackup: vi.fn(),
        checkUpdates: skillsPanelMocks.checkUpdates,
      }));
      return <div data-testid="unified-skills-panel" />;
    },
  );
  MockUnifiedSkillsPanel.displayName = "MockUnifiedSkillsPanel";
  return { default: MockUnifiedSkillsPanel };
});

vi.mock("@/components/UpdateBadge", () => ({
  UpdateBadge: ({ onClick }: any) => (
    <button onClick={onClick}>update-badge</button>
  ),
}));

vi.mock("@/components/settings/ThemeSettings", () => ({
  ThemeSettings: () => <div data-testid="theme-settings" />,
}));

vi.mock("@/components/mcp/McpPanel", () => ({
  default: ({ open, onOpenChange }: any) =>
    open ? (
      <div data-testid="mcp-panel">
        <button onClick={() => onOpenChange(false)}>close-mcp</button>
      </div>
    ) : (
      <button onClick={() => onOpenChange(true)}>open-mcp</button>
    ),
}));

const renderApp = (AppComponent: ComponentType) => {
  const client = new QueryClient();
  return {
    client,
    ...render(
      <QueryClientProvider client={client}>
        <Suspense fallback={<div data-testid="loading">loading</div>}>
          <AppComponent />
        </Suspense>
      </QueryClientProvider>,
    ),
  };
};

function mockRequestHealthReads() {
  server.use(
    http.post("http://tauri.local/get_request_health_diagnostics", () =>
      HttpResponse.json({
        config: { enabled: false },
        diagnostics: [],
      }),
    ),
    http.post("http://tauri.local/get_request_health_overview", () =>
      HttpResponse.json({
        capturedAt: "2026-12-06T10:00:00Z",
        requestLog: { loggingEnabled: true, metrics: null },
        retries: null,
        lifecycle: {
          history: null,
          recovery: {
            owner: "rust",
            enabled: false,
            restartAttempts: 0,
            windowMinutes: 30,
          },
        },
      }),
    ),
    http.post("http://tauri.local/get_request_health_openai_status", () =>
      HttpResponse.json({
        checkedAt: "2026-12-06T10:00:00Z",
        sourceAvailable: true,
        codexApi: "operational",
        responses: "operational",
        incidentHistoryCheckedAt: "2026-12-06T10:00:00Z",
        incidentHistoryAvailable: true,
        incidents: [],
      }),
    ),
  );
}

describe("App integration with MSW", () => {
  // App 集成测试会打开 Radix dialog/focus guard；显式清理可避免 timeout 后污染下一条用例。
  beforeAll(async () => {
    // Let navigation tests measure interaction time after Vitest loads App.
    await import("@/App");
  }, 60_000);

  afterEach(() => {
    cleanup();
  });

  beforeEach(() => {
    resetProviderState();
    toastSuccessMock.mockReset();
    toastErrorMock.mockReset();
    toastWarningMock.mockReset();
    skillsPanelMocks.checkUpdates.mockReset();
    skillsPanelMocks.openDiscovery.mockReset();
    localStorage.setItem("cc-switch-last-view", "providers");
  });

  it("disposes a resize listener that registers after the app unmounts", async () => {
    const window = getCurrentWindow();
    const maximizeState = vi.mocked(window.isMaximized);
    const resize = vi.mocked(window.onResized);
    const unlisten = vi.fn();
    let resolveRegistration!: (off: () => void) => void;
    resize.mockImplementationOnce(
      () => new Promise((resolve) => (resolveRegistration = resolve)),
    );
    resize.mockClear();
    const { default: App } = await import("@/App");
    const { unmount } = renderApp(App);
    await waitFor(() => expect(resize).toHaveBeenCalledOnce());
    const onResize = resize.mock.calls[0][0];
    unmount();

    const readsBeforeResize = maximizeState.mock.calls.length;
    await act(async () => {
      onResize({} as Parameters<typeof onResize>[0]);
      resolveRegistration(unlisten);
    });
    expect(maximizeState).toHaveBeenCalledTimes(readsBeforeResize);
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it("defaults missing and invalid saved views to the Cockpit dashboard", async () => {
    const { getInitialView } = await import("@/App");
    expect(getInitialView({ getItem: () => null })).toBe("cockpitDashboard");
    expect(getInitialView({ getItem: () => "removed-view" })).toBe(
      "cockpitDashboard",
    );
    expect(getInitialView({ getItem: () => "providers" })).toBe("providers");
  });

  it("keeps app navigation usable while a new provider inventory is pending", async () => {
    const readProviders = providersApi.getAll;
    let finishCodex!: (
      providers: Awaited<ReturnType<typeof readProviders>>,
    ) => void;
    const slowRead = new Promise<Awaited<ReturnType<typeof readProviders>>>(
      (resolve) => {
        finishCodex = resolve;
      },
    );
    const read = vi
      .spyOn(providersApi, "getAll")
      .mockImplementation((appId) =>
        appId === "codex" ? slowRead : readProviders(appId),
      );
    try {
      const { default: App } = await import("@/App");
      renderApp(App);
      await waitFor(() =>
        expect(screen.getByTestId("provider-list")).toHaveTextContent(
          "claude-1",
        ),
      );

      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list")).toHaveAttribute(
          "aria-busy",
          "true",
        ),
      );
      expect(screen.getByTestId("provider-list")).not.toHaveTextContent(
        "claude-1",
      );

      fireEvent.click(screen.getByText("switch-claude"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list")).toHaveTextContent(
          "claude-1",
        ),
      );
      expect(screen.getByTestId("provider-list")).toHaveAttribute(
        "aria-busy",
        "false",
      );
    } finally {
      finishCodex({});
      read.mockRestore();
    }
  }, 15_000);

  it("renders provider inventory while the current provider lookup is pending", async () => {
    let finishCurrent!: (providerId: string) => void;
    const currentPending = new Promise<string>((resolve) => {
      finishCurrent = resolve;
    });
    const current = vi
      .spyOn(providersApi, "getCurrent")
      .mockReturnValue(currentPending);
    try {
      const { default: App } = await import("@/App");
      renderApp(App);

      await waitFor(() => {
        const list = screen.getByTestId("provider-list");
        expect(list).toHaveTextContent("claude-1");
        expect(list).toHaveAttribute("aria-busy", "false");
        expect(current).toHaveBeenCalledWith("claude");
      });
      expect(screen.getByTestId("current-provider")).toBeEmptyDOMElement();

      await act(async () => finishCurrent("claude-1"));
      await waitFor(() =>
        expect(screen.getByTestId("current-provider")).toHaveTextContent(
          "claude-1",
        ),
      );
    } finally {
      finishCurrent("claude-1");
      current.mockRestore();
    }
  }, 15_000);

  it.each([
    { navigation: "staying in Codex", switchDuring: null },
    {
      navigation: "staying in Codex when deletion fails",
      switchDuring: null,
      deleteFails: true,
    },
    {
      navigation: "switching to Claude during the current lookup",
      switchDuring: "lookup",
    },
    {
      navigation: "switching to Claude during the fallback switch",
      switchDuring: "fallback",
    },
    {
      navigation:
        "switching to Claude during the fallback switch when deletion fails",
      switchDuring: "fallback",
      deleteFails: true,
    },
  ])(
    "waits for the current provider before deleting an active MultiRouter when $navigation",
    async ({ switchDuring, deleteFails }) => {
      setProviders("codex", {
        "codex-router": {
          id: "codex-router",
          name: "MultiRouter",
          settingsConfig: {
            codexRouting: { schemaVersion: 2, enabled: true, routes: [] },
          },
        },
        "codex-openai": {
          id: "codex-openai",
          name: "OpenAI",
          settingsConfig: {},
          category: "official",
        },
      });
      setCurrentProviderId("codex", "codex-router");

      let finishCurrent!: (providerId: string) => void;
      const currentPending = new Promise<string>((resolve) => {
        finishCurrent = resolve;
      });
      const readCurrent = providersApi.getCurrent;
      const current = vi
        .spyOn(providersApi, "getCurrent")
        .mockImplementation((appId) =>
          appId === "codex" ? currentPending : readCurrent(appId),
        );
      let finishFallback!: () => void;
      const fallbackPending = new Promise<void>((resolve) => {
        finishFallback = resolve;
      });
      const performSwitch = providersApi.switch;
      const switchProvider = vi
        .spyOn(providersApi, "switch")
        .mockImplementationOnce(async (providerId, appId) => {
          await fallbackPending;
          return performSwitch(providerId, appId);
        });
      const deleteProvider = vi.spyOn(providersApi, "delete");
      if (deleteFails) {
        deleteProvider.mockRejectedValueOnce(
          new Error("Router deletion rejected"),
        );
      }
      const readProviders = vi.spyOn(providersApi, "getAll");
      try {
        const { default: App } = await import("@/App");
        const { client } = renderApp(App);
        fireEvent.click(screen.getByText("switch-codex"));

        fireEvent.click(await screen.findByText("delete codex-router"));
        readProviders.mockClear();
        const projectionKey = orchestrationProjectionQuery.queryKey;
        const routerProjectionKey =
          codexMultiRouterProjectionQueryKey("codex-router");
        const previousProjection = {
          schemaVersion: 2,
          routerProviderId: "codex-router",
          state: "ready" as const,
          dependencyFingerprint: "codex-router-before-delete",
          generatedAt: "2026-01-01T00:00:00Z",
          warnings: [],
          routes: [],
        };
        client.setQueryData(projectionKey, previousProjection);
        client.setQueryData(routerProjectionKey, previousProjection);
        expect(screen.getByTestId("current-provider")).toBeEmptyDOMElement();
        await act(async () => {
          fireEvent.click(await screen.findByText("confirm-delete"));
        });
        expect(deleteProvider).not.toHaveBeenCalled();

        if (switchDuring === "lookup") {
          fireEvent.click(screen.getByText("switch-claude"));
          expect(screen.getByTestId("app-switcher")).toHaveTextContent(
            "claude",
          );
          expect(switchProvider).not.toHaveBeenCalled();
        }

        current.mockImplementation(readCurrent);
        await act(async () => finishCurrent("codex-router"));
        await waitFor(() =>
          expect(switchProvider).toHaveBeenCalledWith("codex-openai", "codex"),
        );
        if (switchDuring === "fallback") {
          fireEvent.click(screen.getByText("switch-claude"));
          expect(screen.getByTestId("app-switcher")).toHaveTextContent(
            "claude",
          );
          expect(deleteProvider).not.toHaveBeenCalled();
        }

        current.mockClear();
        await act(async () => finishFallback());
        await waitFor(() => {
          expect(deleteProvider).toHaveBeenCalledWith("codex-router", "codex");
        });
        expect(switchProvider.mock.invocationCallOrder[0]).toBeLessThan(
          deleteProvider.mock.invocationCallOrder[0],
        );

        if (switchDuring) {
          await waitFor(() => {
            if (deleteFails) {
              expect(toastErrorMock).toHaveBeenCalled();
              expect(
                client.getQueryState(["providers", "codex"])?.isInvalidated,
              ).toBe(true);
            } else {
              expect(screen.queryByTestId("confirm-dialog")).toBeNull();
            }
          });
          fireEvent.click(screen.getByText("switch-codex"));
        }

        await waitFor(() => {
          expect(screen.getByTestId("current-provider")).toHaveTextContent(
            "codex-openai",
          );
          expect(client.getQueryData(projectionKey)).toBeUndefined();
          expect(client.getQueryData(routerProjectionKey)).toBeUndefined();
          if (deleteFails) {
            expect(toastErrorMock).toHaveBeenCalled();
            expect(screen.getByText("delete codex-router")).toBeInTheDocument();
            expect(screen.getByTestId("confirm-dialog")).toBeInTheDocument();
          } else {
            expect(screen.queryByText("delete codex-router")).toBeNull();
            expect(screen.queryByTestId("confirm-dialog")).toBeNull();
          }
        });
        const deleteOrder = deleteProvider.mock.invocationCallOrder[0];
        const codexInventoryReadOrder =
          readProviders.mock.invocationCallOrder.filter(
            (_, index) => readProviders.mock.calls[index][0] === "codex",
          );
        const codexSelectionReadOrder = current.mock.invocationCallOrder.filter(
          (_, index) => current.mock.calls[index][0] === "codex",
        );
        expect(codexInventoryReadOrder).toHaveLength(1);
        expect(codexInventoryReadOrder[0]).toBeGreaterThan(deleteOrder);
        expect(codexSelectionReadOrder).toHaveLength(1);
        expect(codexSelectionReadOrder[0]).toBeGreaterThan(deleteOrder);
      } finally {
        finishCurrent("codex-router");
        finishFallback();
        current.mockRestore();
        switchProvider.mockRestore();
        deleteProvider.mockRestore();
        readProviders.mockRestore();
      }
    },
    15_000,
  );

  it("covers basic provider flows via real hooks", async () => {
    const { default: App } = await import("@/App");
    renderApp(App);

    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "claude-1",
      ),
    );

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );

    fireEvent.click(screen.getByText("usage"));
    expect(screen.getByTestId("usage-modal")).toBeInTheDocument();
    fireEvent.click(screen.getByText("save-script"));
    fireEvent.click(screen.getByText("close-usage"));

    fireEvent.click(screen.getByText("create"));
    expect(screen.getByTestId("add-provider-dialog")).toBeInTheDocument();
    fireEvent.click(screen.getByText("confirm-add"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toMatch(
        /New codex Provider/,
      ),
    );

    fireEvent.click(screen.getByText("edit"));
    expect(screen.getByTestId("edit-provider-dialog")).toBeInTheDocument();
    fireEvent.click(screen.getByText("confirm-edit"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toMatch(
        /-edited/,
      ),
    );

    fireEvent.click(screen.getByText("switch"));
    fireEvent.click(screen.getByText("duplicate"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toMatch(/copy/),
    );

    fireEvent.click(screen.getByText("open-website"));

    emitTauriEvent("provider-switched", {
      appType: "codex",
      providerId: "codex-2",
    });

    expect(toastErrorMock).not.toHaveBeenCalled();
    expect(toastSuccessMock).toHaveBeenCalled();
  }, 30_000);

  it("shows toast when auto sync fails in background", async () => {
    const { default: App } = await import("@/App");
    renderApp(App);

    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "claude-1",
      ),
    );

    expect(() => {
      emitTauriEvent("webdav-sync-status-updated", null);
    }).not.toThrow();
    expect(toastErrorMock).not.toHaveBeenCalled();

    emitTauriEvent("webdav-sync-status-updated", {
      source: "auto",
      status: "error",
      error: "network timeout",
    });

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalled();
    });

    toastErrorMock.mockReset();
    expect(() => {
      emitTauriEvent("s3-sync-status-updated", null);
    }).not.toThrow();
    expect(toastErrorMock).not.toHaveBeenCalled();

    emitTauriEvent("s3-sync-status-updated", {
      source: "auto",
      status: "error",
      error: "s3 timeout",
    });

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalled();
    });
  }, 30_000);

  it("serializes startup attention so every visible recovery and routing action stays clickable", async () => {
    setSettings({ firstRunNoticeConfirmed: false });
    const observedReport = {
      state: "external_drift",
      providerId: "codex-router",
      expectedFingerprint: "expected",
      actualFingerprint: "actual",
      changedKeys: ["model"],
      reason: null,
      runtimeActivation: {
        state: "current",
        appServerStartedAt: null,
        configModifiedAt: null,
        reason: null,
      },
    };
    const resolveRequest = vi.fn();
    server.use(
      http.post("http://tauri.local/get_pending_recovery_outcomes", () =>
        HttpResponse.json([
          {
            id: "unclean-exit-1",
            generation: 7,
            operation: "startup",
            kind: "uncleanExit",
            severity: "warning",
            appType: "codex",
            keptFields: [],
            lostFields: [],
            nextStep: "reviewRecoveryResults",
            timestamp: "2026-08-31T10:00:00Z",
          },
        ]),
      ),
      http.post("http://tauri.local/acknowledge_recovery_outcomes", () =>
        HttpResponse.json(true),
      ),
      http.post("http://tauri.local/get_proxy_status", () =>
        HttpResponse.json({
          running: true,
          address: "127.0.0.1",
          port: 17801,
          active_connections: 0,
          total_requests: 0,
          success_requests: 0,
          failed_requests: 0,
          success_rate: 0,
          uptime_seconds: 1,
          current_provider: "codex-router",
          current_provider_id: "codex-router",
          last_request_at: null,
          last_error: null,
          failover_count: 0,
          active_targets: [],
        }),
      ),
      http.post("http://tauri.local/get_proxy_takeover_status", () =>
        HttpResponse.json({
          claude: false,
          codex: true,
          gemini: false,
          grokbuild: false,
        }),
      ),
      http.post("http://tauri.local/inspect_codex_config_consistency", () =>
        HttpResponse.json(observedReport),
      ),
      http.post(
        "http://tauri.local/resolve_codex_config_consistency",
        async ({ request }) => {
          resolveRequest(await request.json());
          return HttpResponse.json({
            ...observedReport,
            state: "consistent",
            changedKeys: [],
          });
        },
      ),
    );

    const { default: App } = await import("@/App");
    renderApp(App);

    await waitFor(() => expect(toastWarningMock).toHaveBeenCalledTimes(1));
    expect(
      screen.queryByText("Codex configuration differs from CCSM"),
    ).toBeNull();
    expect(screen.queryByText("Welcome to CC Switch")).toBeNull();
    expect(screen.queryByText("Codex local routing is enabled")).toBeNull();
    expect(document.body.style.pointerEvents).not.toBe("none");

    const recoveryOptions = toastWarningMock.mock.calls[0]?.[1] as
      { onDismiss?: () => void } | undefined;
    expect(recoveryOptions?.onDismiss).toEqual(expect.any(Function));
    act(() => recoveryOptions?.onDismiss?.());

    expect(
      await screen.findByText("Codex configuration differs from CCSM"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Welcome to CC Switch")).toBeNull();
    expect(screen.queryByText("Codex local routing is enabled")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Handle later" }));
    await waitFor(() =>
      expect(resolveRequest).toHaveBeenCalledWith({
        observedReport,
        action: "later",
      }),
    );

    expect(await screen.findByText("Welcome to CC Switch")).toBeInTheDocument();
    expect(screen.queryByText("Codex local routing is enabled")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Got it" }));

    expect(
      await screen.findByText("Codex local routing is enabled"),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Got it" }));
    await waitFor(() =>
      expect(screen.queryByText("Codex local routing is enabled")).toBeNull(),
    );
  }, 30_000);

  it("offers safe port release from the blocking recovery toast", async () => {
    let forcedAppType: string | undefined;
    server.use(
      http.post("http://tauri.local/get_pending_recovery_outcomes", () =>
        HttpResponse.json([
          {
            id: "port-owner-1",
            generation: 8,
            operation: "proxy_listener_ownership",
            kind: "portOwnedByUnknownOwner",
            severity: "error",
            appType: "codex",
            keptFields: [],
            lostFields: [],
            nextStep: "changeProxyPortOrInspectOwner",
            timestamp: "2026-09-01T10:00:00Z",
          },
        ]),
      ),
      http.post(
        "http://tauri.local/force_release_proxy_port_and_restore_takeover",
        async ({ request }) => {
          const body = (await request.json()) as { appType?: string };
          forcedAppType = body.appType;
          return HttpResponse.json({
            appType: "codex",
            port: 15721,
            releasedPid: 41372,
            takeoverRestored: true,
          });
        },
      ),
      http.post("http://tauri.local/acknowledge_recovery_outcomes", () =>
        HttpResponse.json(true),
      ),
    );

    const { default: App } = await import("@/App");
    renderApp(App);

    await waitFor(() => expect(toastErrorMock).toHaveBeenCalled());
    const recoveryOptions = toastErrorMock.mock.calls[0]?.[1] as
      { action?: { label?: string; onClick?: () => void } } | undefined;
    expect(recoveryOptions?.action?.label).toBe(
      "Release port and restore takeover",
    );
    act(() => recoveryOptions?.action?.onClick?.());

    await waitFor(() => expect(forcedAppType).toBe("codex"));
    await waitFor(() =>
      expect(toastSuccessMock).toHaveBeenCalledWith(
        "The old CCSM listener was released and takeover was restored",
      ),
    );
  }, 30_000);

  it("duplicates openclaw providers with a generated key that avoids live-only ids", async () => {
    setProviders("openclaw", {
      deepseek: {
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {
          baseUrl: "https://api.deepseek.com",
          apiKey: "test-key",
          api: "openai-completions",
          models: [],
        },
        category: "custom",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("openclaw", "deepseek");
    setLiveProviderIds("openclaw", ["deepseek-copy"]);

    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-openclaw"));

    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "deepseek",
      ),
    );

    fireEvent.click(screen.getByText("duplicate"));

    await waitFor(() => {
      const providerList = screen.getByTestId("provider-list").textContent;
      expect(providerList).toContain("deepseek-copy-2");
      expect(providerList).toContain("DeepSeek copy");
    });

    expect(toastErrorMock).not.toHaveBeenCalledWith(
      expect.stringContaining("Provider key is required for openclaw"),
    );
  });

  it("selects Pi when it is the only visible app and the saved app is hidden", async () => {
    const previousApp = localStorage.getItem("cc-switch-last-app");
    localStorage.setItem("cc-switch-last-app", "claude");
    setSettings({
      visibleApps: {
        claude: false,
        "claude-desktop": false,
        codex: false,
        gemini: false,
        grokbuild: false,
        opencode: false,
        openclaw: false,
        hermes: false,
        pi: true,
      },
    });
    setProviders("pi", {
      "pi-only": {
        id: "pi-only",
        name: "Visible Pi provider",
        settingsConfig: {},
      },
    });
    const { default: App } = await import("@/App");
    const { unmount, client } = renderApp(App);
    try {
      await waitFor(() =>
        expect(
          within(screen.getByTestId("app-switcher")).getByText("pi"),
        ).toBeInTheDocument(),
      );
      await waitFor(() =>
        expect(screen.getByTestId("provider-list").textContent).toContain(
          "pi-only",
        ),
      );
    } finally {
      unmount();
      client.clear();
      if (previousApp === null) {
        localStorage.removeItem("cc-switch-last-app");
      } else {
        localStorage.setItem("cc-switch-last-app", previousApp);
      }
    }
  }, 30_000);

  it("duplicates Pi providers with a key that avoids authoritative native IDs", async () => {
    setProviders("pi", {
      deepseek: {
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "test-key",
          api: "openai-completions",
          models: [],
        },
        category: "custom",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("pi", "deepseek");
    server.use(
      http.post("http://tauri.local/get_pi_current_state", () =>
        HttpResponse.json({
          enabledProviderIds: ["deepseek-copy"],
          defaultProviderId: null,
        }),
      ),
    );

    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-pi"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "deepseek",
      ),
    );

    fireEvent.click(screen.getByText("duplicate"));

    await waitFor(() => {
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "deepseek-copy-2",
      );
    });
  }, 30_000);

  it("reads Pi provider inventory and current provider once after a tray switch", async () => {
    const before = { id: "before", name: "Before", settingsConfig: {} };
    const after = { id: "after", name: "After", settingsConfig: {} };
    setProviders("pi", { before });
    setCurrentProviderId("pi", before.id);

    const { default: App } = await import("@/App");
    const { client } = renderApp(App);
    fireEvent.click(screen.getByText("switch-pi"));
    await waitFor(() => {
      expect(screen.getByTestId("current-provider")).toHaveTextContent(
        before.id,
      );
      expect(screen.getByTestId("provider-list")).toHaveTextContent(
        before.name,
      );
      expect(client.isFetching({ queryKey: ["providers", "pi"] })).toBe(0);
    });

    const getAll = vi.spyOn(providersApi, "getAll");
    const getCurrent = vi.spyOn(providersApi, "getCurrent");
    try {
      setProviders("pi", { before, after });
      setCurrentProviderId("pi", after.id);
      act(() => {
        emitTauriEvent("provider-switched", {
          appType: "pi",
          providerId: after.id,
        });
      });

      await waitFor(() => {
        expect(screen.getByTestId("current-provider")).toHaveTextContent(
          after.id,
        );
        expect(screen.getByTestId("provider-list")).toHaveTextContent(
          after.name,
        );
      });
      expect(getAll.mock.calls).toEqual([["pi"]]);
      expect(getCurrent.mock.calls).toEqual([["pi"]]);
    } finally {
      getAll.mockRestore();
      getCurrent.mockRestore();
    }
  }, 30_000);

  it("invalidates Pi provider state even when native removal fails", async () => {
    setProviders("pi", {
      deepseek: {
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {},
        category: "custom",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("pi", "deepseek");
    server.use(
      http.post("http://tauri.local/remove_provider_from_live_config", () =>
        HttpResponse.json("write conflict", { status: 500 }),
      ),
    );

    const { default: App } = await import("@/App");
    const { client } = renderApp(App);
    const invalidateSpy = vi.spyOn(client, "invalidateQueries");
    fireEvent.click(screen.getByText("switch-pi"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "deepseek",
      ),
    );

    fireEvent.click(screen.getByText("remove-from-config"));
    fireEvent.click(await screen.findByText("confirm-delete"));

    await waitFor(() => {
      const currentStateQuery = client.getQueryCache().build(client, {
        queryKey: ["pi", "currentState"] as QueryKey,
      });
      expect(
        invalidateSpy.mock.calls.some(([filters]) => {
          if (filters?.predicate?.(currentStateQuery)) return true;
          return filters?.queryKey
            ? matchQuery({ queryKey: filters.queryKey }, currentStateQuery)
            : false;
        }),
      ).toBe(true);
    });
    expect(toastErrorMock).toHaveBeenCalled();
  }, 30_000);

  it("opens Codex MultiRouter provider edits in the router workspace", async () => {
    setProviders("codex", {
      "codex-router": {
        id: "codex-router",
        name: "OpenAI Multi-Model Router",
        settingsConfig: {
          codexRouting: {
            enabled: true,
            defaultRouteId: "openai-official",
            routes: [
              {
                id: "openai-official",
                enabled: true,
                targetProviderId: "codex-openai",
                match: { prefixes: ["gpt-"] },
              },
            ],
          },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("codex", "codex-router");

    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-router",
      ),
    );

    fireEvent.click(screen.getByText("edit"));

    await waitFor(() =>
      expect(screen.getByTestId("codex-router-workspace")).toBeInTheDocument(),
    );
    expect(screen.queryByTestId("edit-provider-dialog")).toBeNull();
    expect(screen.getByTestId("codex-router-target").textContent).toBe(
      "codex-router",
    );
    expect(screen.getByTestId("codex-router-tab").textContent).toBe("routes");
  });

  it("opens explicit migration instead of directly enabling a schema v1 MultiRouter", async () => {
    setProviders("codex", {
      "legacy-codex-router": {
        id: "legacy-codex-router",
        name: "Legacy MultiRouter",
        settingsConfig: {
          codexRouting: {
            enabled: true,
            routes: [
              {
                id: "legacy-route",
                upstream: { apiFormat: "openai_chat", apiKey: "secret" },
              },
            ],
          },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("codex", "legacy-codex-router");

    const { default: App } = await import("@/App");
    renderApp(App);
    expect(
      screen.getByRole("toolbar", { name: "Application toolbar" }),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByText("switch-codex"));
    expect(
      screen.getByRole("region", { name: "Codex session recovery" }),
    ).toBeInTheDocument();
    expect(
      screen.getByTestId("codex-usage-limit-resume-row"),
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(
        screen.getByTestId("codex-usage-limit-resume-button"),
      ).toHaveTextContent("No eligible chats"),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-button"),
    ).toBeDisabled();
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "legacy-codex-router",
      ),
    );

    fireEvent.click(screen.getByText("switch"));

    const wizard = await screen.findByTestId("codex-multirouter-wizard");
    expect(wizard).toHaveAttribute("data-mode", "edit");
    expect(wizard).toHaveAttribute("data-plan-id", "legacy-codex-router");
  }, 30_000);

  it("opens an enabled schema-v2 MultiRouter before post-switch refreshes finish", async () => {
    setProviders("codex", {
      "codex-router": {
        id: "codex-router",
        name: "OpenAI Multi-Model Router",
        settingsConfig: {
          codexRouting: { schemaVersion: 2, enabled: true, routes: [] },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("codex", "codex-router");

    let releaseRefresh!: () => void;
    const pendingRefresh = new Promise<void>((resolve) => {
      releaseRefresh = resolve;
    });

    try {
      const { default: App } = await import("@/App");
      const { client } = renderApp(App);
      const refetchSpy = vi
        .spyOn(client, "refetchQueries")
        .mockImplementation((filters) => {
          const queryKey = filters?.queryKey;
          return queryKey?.[0] === "proxyStatus"
            ? pendingRefresh
            : Promise.resolve();
        });

      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list").textContent).toContain(
          "codex-router",
        ),
      );

      refetchSpy.mockClear();
      fireEvent.click(screen.getByText("switch"));

      expect(
        await screen.findByTestId("codex-router-workspace"),
      ).toBeInTheDocument();
      const refreshedKeys = refetchSpy.mock.calls.map(
        ([filters]) => filters?.queryKey,
      );
      for (const expectedKey of [
        ["providers", "codex"],
        ["proxyStatus"],
        ["proxyTakeoverStatus"],
        ["usage"],
      ]) {
        expect(
          refreshedKeys.filter((key) => key?.[0] === expectedKey[0]),
        ).toEqual([expectedKey]);
      }
    } finally {
      releaseRefresh();
    }
  }, 30_000);

  it("does not redirect into the router workspace after navigation changes during a switch", async () => {
    setProviders("codex", {
      "codex-router": {
        id: "codex-router",
        name: "OpenAI Multi-Model Router",
        settingsConfig: {
          codexRouting: { schemaVersion: 2, enabled: true, routes: [] },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("codex", "codex-router");

    let releaseSwitch!: () => void;
    const pendingSwitch = new Promise<Response>((resolve) => {
      releaseSwitch = () => resolve(HttpResponse.json(true));
    });
    server.use(
      http.post("http://tauri.local/switch_provider", () => pendingSwitch),
    );

    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-router",
      ),
    );

    fireEvent.click(screen.getByText("switch"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list")).toHaveAttribute(
        "aria-busy",
        "true",
      ),
    );
    fireEvent.click(screen.getByText("switch-claude"));
    expect(screen.getByTestId("app-switcher")).toHaveTextContent("claude");

    releaseSwitch();
    await waitFor(() =>
      expect(screen.queryByTestId("codex-router-workspace")).toBeNull(),
    );
  }, 30_000);

  it("starts a new Codex MultiRouter draft explicitly from the refreshed entry", async () => {
    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );

    fireEvent.click(screen.getByText("open-multirouter-entry"));

    expect(
      await screen.findByText("Configure multi-model routing"),
    ).toBeInTheDocument();
    expect(screen.getByText("Create new configuration")).toBeInTheDocument();
    expect(screen.getByText("Edit existing configuration")).toBeInTheDocument();
    expect(
      screen.getByText(
        "No MultiRouter exists yet. Create a new configuration first.",
      ),
    ).toBeInTheDocument();
    expect(screen.getByText("Open workspace directly")).toBeInTheDocument();

    const manageOrchestration = screen.getByText(
      "Manage orchestration profiles",
    );
    expect(manageOrchestration.closest("button")?.parentElement).toHaveClass(
      "min-h-0",
      "overflow-y-auto",
    );
    fireEvent.click(manageOrchestration);

    expect(
      await screen.findByTestId("orchestration-profiles-panel"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Configure multi-model routing")).toBeNull();

    fireEvent.click(screen.getByText("close-orchestration-profiles"));
    await waitFor(() =>
      expect(screen.queryByTestId("orchestration-profiles-panel")).toBeNull(),
    );

    fireEvent.click(screen.getByText("open-multirouter-entry"));
    await screen.findByText("Configure multi-model routing");
    fireEvent.click(screen.getByText("Create new configuration"));

    const wizard = await screen.findByTestId("codex-multirouter-wizard");
    expect(wizard).toHaveAttribute("data-mode", "create");
    expect(wizard).toHaveAttribute("data-plan-id", "");
  });

  it("excludes internal protocol facades from the existing router picker", async () => {
    const facade = {
      id: "kimi-source",
      name: "Kimi protocol facade",
      category: "custom" as const,
      settingsConfig: {
        codexProtocolSet: { version: 1, role: "facade" },
        codexRouting: { enabled: true, version: 2, routes: [] },
      },
    };
    const router = {
      id: "user-router",
      name: "My real router",
      category: "custom" as const,
      settingsConfig: {
        codexRouting: { enabled: true, version: 2, routes: [] },
      },
    };
    setProviders("codex", { [facade.id]: facade, [router.id]: router });
    const projection = vi
      .spyOn(providersApi, "getCodexEditorProviders")
      .mockResolvedValue({
        [facade.id]: { ...facade, settingsConfig: {} },
        [router.id]: router,
      });
    try {
      const { default: App } = await import("@/App");
      renderApp(App);
      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list").textContent).toContain(
          "kimi-source",
        ),
      );
      expect(projection).not.toHaveBeenCalled();
      fireEvent.click(screen.getByText("open-multirouter-entry"));
      // Startup notices may still be open while the picker refreshes providers.
      const dialog = await screen.findByRole("dialog", {
        name: "Configure multi-model routing",
      });
      expect(
        await within(dialog).findByText("My real router"),
      ).toBeInTheDocument();
      expect(within(dialog).queryByText("Kimi protocol facade")).toBeNull();
    } finally {
      projection.mockRestore();
    }
  });

  it("blocks router creation when owned protocol sources cannot be restored safely", async () => {
    setProviders("codex", {
      "broken-source": {
        id: "broken-source",
        name: "Broken source",
        settingsConfig: {
          codexProtocolSet: { version: 1, role: "facade" },
        },
      },
    });
    const projection = vi
      .spyOn(providersApi, "getCodexEditorProviders")
      .mockRejectedValue(new Error("invalid ownership"));
    try {
      const { default: App } = await import("@/App");
      renderApp(App);
      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list").textContent).toContain(
          "broken-source",
        ),
      );
      fireEvent.click(screen.getByText("open-multirouter-entry"));
      await screen.findByText(
        /Protocol adaptation could not be safely restored/,
      );
      fireEvent.click(await screen.findByText("Create new configuration"));
      expect(screen.queryByTestId("codex-multirouter-wizard")).toBeNull();
      expect(toastErrorMock).toHaveBeenCalledWith(
        expect.stringContaining(
          "Protocol adaptation could not be safely restored",
        ),
      );
      projection.mockResolvedValue({
        "broken-source": {
          id: "broken-source",
          name: "Restored source",
          settingsConfig: {},
        },
      });
      const dialog = screen.getByRole("dialog", {
        name: "Configure multi-model routing",
      });
      fireEvent.click(within(dialog).getByRole("button", { name: "Retry" }));
      await within(dialog).findByText(/No MultiRouter exists yet/);
      fireEvent.click(within(dialog).getByText("Create new configuration"));
      expect(
        await screen.findByTestId("codex-multirouter-wizard"),
      ).toHaveAttribute("data-mode", "create");
    } finally {
      projection.mockRestore();
    }
  });

  it("returns a committed source to the wizard with one provider read and skips reads on cancel", async () => {
    const { default: App } = await import("@/App");
    const { client } = renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );
    fireEvent.click(screen.getByText("open-multirouter-entry"));
    fireEvent.click(await screen.findByText("Create new configuration"));
    const addFromWizard = await screen.findByText("add-provider");
    await waitFor(() =>
      expect(client.isFetching({ queryKey: ["providers", "codex"] })).toBe(0),
    );

    const getAll = vi.spyOn(providersApi, "getAll");
    try {
      fireEvent.click(addFromWizard);
      expect(screen.getByTestId("add-provider-dialog")).toBeInTheDocument();
      fireEvent.click(screen.getByText("close-add"));
      expect(getAll).not.toHaveBeenCalled();
      expect(screen.getByTestId("codex-multirouter-wizard")).toHaveAttribute(
        "data-new-provider-ids",
        "",
      );

      fireEvent.click(addFromWizard);
      fireEvent.click(screen.getByText("confirm-add"));
      await waitFor(() =>
        expect(screen.queryByTestId("add-provider-dialog")).toBeNull(),
      );
      const inventory = client.getQueryData<{
        providers: Record<string, { name: string }>;
      }>(["providers", "codex"]);
      const savedId = Object.entries(inventory?.providers ?? {}).find(
        ([, provider]) => provider.name === "New codex Provider",
      )?.[0];
      expect(savedId).toEqual(expect.any(String));
      expect(screen.getByTestId("codex-multirouter-wizard")).toHaveAttribute(
        "data-new-provider-ids",
        savedId,
      );
      expect(getAll).toHaveBeenCalledTimes(1);
      expect(getAll).toHaveBeenCalledWith("codex");
    } finally {
      getAll.mockRestore();
    }
  }, 30_000);

  it("keeps the current wizard draft mounted while editing and saving a provider", async () => {
    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );
    fireEvent.click(screen.getByText("open-multirouter-entry"));
    fireEvent.click(await screen.findByText("Create new configuration"));

    fireEvent.click(screen.getByText("edit-wizard-provider"));
    expect(screen.getByTestId("edit-provider-dialog")).toBeInTheDocument();
    expect(screen.getByTestId("codex-multirouter-wizard")).toBeInTheDocument();

    fireEvent.click(screen.getByText("close-edit"));
    expect(screen.queryByTestId("edit-provider-dialog")).toBeNull();
    expect(screen.getByTestId("codex-multirouter-wizard")).toBeInTheDocument();

    fireEvent.click(screen.getByText("edit-wizard-provider"));
    fireEvent.click(screen.getByText("confirm-edit"));
    await waitFor(() =>
      expect(screen.queryByTestId("edit-provider-dialog")).toBeNull(),
    );
    expect(screen.getByTestId("codex-multirouter-wizard")).toBeInTheDocument();
  }, 30_000);

  it("routes the wizard history-repair action to the Codex session manager exactly once", async () => {
    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );
    fireEvent.click(screen.getByText("open-multirouter-entry"));
    fireEvent.click(await screen.findByText("Create new configuration"));
    fireEvent.click(await screen.findByText("open-history-repair"));

    const sessionManager = await screen.findByTestId("session-manager-page");
    expect(sessionManager).toHaveAttribute("data-app-id", "codex");
    expect(sessionManager).toHaveAttribute(
      "data-initial-history-repair",
      "true",
    );
    expect(screen.queryByTestId("codex-multirouter-wizard")).toBeNull();

    fireEvent.click(screen.getByText("consume-history-repair"));
    await waitFor(() =>
      expect(screen.getByTestId("session-manager-page")).toHaveAttribute(
        "data-initial-history-repair",
        "false",
      ),
    );
  });

  it("edits the exact MultiRouter selected from multiple saved plans", async () => {
    setProviders("codex", {
      "router-primary": {
        id: "router-primary",
        name: "主路由",
        settingsConfig: { codexRouting: { enabled: true, routes: [] } },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
      "router-lab": {
        id: "router-lab",
        name: "实验路由",
        settingsConfig: { codexRouting: { enabled: true, routes: [] } },
        category: "aggregator",
        sortIndex: 1,
        createdAt: Date.now() + 1,
      },
    });
    setCurrentProviderId("codex", "router-primary");

    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "router-lab",
      ),
    );

    fireEvent.click(screen.getByText("open-multirouter-entry"));
    expect(await screen.findByText("主路由")).toBeInTheDocument();
    expect(screen.getByText("实验路由")).toBeInTheDocument();
    fireEvent.click(screen.getByText("实验路由"));

    const wizard = await screen.findByTestId("codex-multirouter-wizard");
    expect(wizard).toHaveAttribute("data-mode", "edit");
    expect(wizard).toHaveAttribute("data-plan-id", "router-lab");
  });

  it("opens the MultiRouter status workspace from the entry choice and links to the cockpit", async () => {
    setSettings({ firstRunNoticeConfirmed: true });
    setProviders("codex", {
      "codex-router": {
        id: "codex-router",
        name: "OpenAI Multi-Model Router",
        settingsConfig: {
          codexRouting: {
            enabled: true,
            routes: [],
          },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("codex", "codex-router");
    mockRequestHealthReads();

    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-router",
      ),
    );

    fireEvent.click(screen.getByText("open-multirouter-entry"));
    fireEvent.click(await screen.findByText("Open workspace directly"));

    await waitFor(() =>
      expect(screen.getByTestId("codex-router-workspace")).toBeInTheDocument(),
    );
    expect(screen.getByTestId("codex-router-target").textContent).toBe(
      "codex-router",
    );
    expect(screen.getByTestId("codex-router-tab").textContent).toBe("status");
    expect(screen.getByTestId("codex-router-workspace")).toHaveAttribute(
      "data-runtime-ready-wired",
      "false",
    );
    fireEvent.click(screen.getByText("open-workspace-cockpit"));
    expect(
      await screen.findByRole("heading", { name: "Operations overview" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId("codex-router-workspace"),
    ).not.toBeInTheDocument();
  });

  it("returns provider editing to the router workspace that opened it", async () => {
    setProviders("codex", {
      "codex-router": {
        id: "codex-router",
        name: "OpenAI Multi-Model Router",
        settingsConfig: {
          codexRouting: { schemaVersion: 2, enabled: true, routes: [] },
        },
        category: "aggregator",
        sortIndex: 0,
        createdAt: Date.now(),
      },
      "codex-source": {
        id: "codex-source",
        name: "Codex Source",
        settingsConfig: {
          modelCatalog: { models: [{ model: "gpt-test" }] },
        },
        category: "custom",
        sortIndex: 1,
        createdAt: Date.now() + 1,
      },
    });
    setCurrentProviderId("codex", "codex-router");

    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-codex"));
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-router",
      ),
    );
    fireEvent.click(screen.getByText("edit"));
    await screen.findByTestId("codex-router-workspace");

    fireEvent.click(screen.getByText("edit-workspace-provider"));
    expect(screen.getByTestId("edit-provider-dialog")).toBeInTheDocument();
    expect(screen.getByTestId("codex-router-workspace")).toBeInTheDocument();

    fireEvent.click(screen.getByText("close-edit"));
    expect(screen.queryByTestId("edit-provider-dialog")).toBeNull();
    expect(screen.getByTestId("codex-router-workspace")).toBeInTheDocument();
  });

  it("targets the cockpit's inline retry activity from the Codex header", async () => {
    setSettings({ firstRunNoticeConfirmed: true });
    mockRequestHealthReads();
    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-codex"));

    fireEvent.click(
      await screen.findByRole("button", { name: "Open stream retry activity" }),
    );

    expect(
      await screen.findByTestId("stream-retry-activity-panel"),
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId("codex-router-workspace"),
    ).not.toBeInTheDocument();
  });

  it.each([null, "requestHealth"])(
    "opens the cockpit at launch with the saved view %s",
    async (savedView) => {
      setSettings({ firstRunNoticeConfirmed: true });
      if (savedView === null) {
        localStorage.removeItem("cc-switch-last-view");
      } else {
        localStorage.setItem("cc-switch-last-view", savedView);
      }
      mockRequestHealthReads();
      const { default: App } = await import("@/App");
      renderApp(App);
      expect(
        await screen.findByRole("heading", { name: "Operations overview" }),
      ).toBeInTheDocument();
      await waitFor(() => {
        const status = screen.getByRole("region", { name: "OpenAI Status" });
        expect(
          within(status).getByText("Codex API and Responses operational"),
        ).toBeVisible();
      });
      const pagination = screen.getByRole("navigation", { name: "Main pages" });
      expect(
        screen.getByRole("main").compareDocumentPosition(pagination) &
          Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
      expect(
        within(pagination).getByRole("button", { name: "Cockpit Dashboard" }),
      ).toHaveAttribute("aria-current", "page");
      await userEvent.click(
        within(pagination).getByRole("button", { name: "Providers" }),
      );
      expect(await screen.findByTestId("provider-list")).toBeInTheDocument();
      expect(
        within(pagination).getByRole("button", { name: "Providers" }),
      ).toHaveAttribute("aria-current", "page");
      await userEvent.click(
        within(pagination).getByRole("button", { name: "Cockpit Dashboard" }),
      );
      expect(
        await screen.findByRole("heading", { name: "Operations overview" }),
      ).toBeInTheDocument();
    },
  );

  it("opens Codex Shutdown as a main page from Providers", async () => {
    setSettings({ firstRunNoticeConfirmed: true, language: "en" });
    server.use(
      http.post("http://tauri.local/get_codex_shutdown_status", () =>
        HttpResponse.json({
          phase: "disarmed",
          dryRun: true,
          secondsRemaining: null,
          blockers: [],
          error: null,
        }),
      ),
      http.post("http://tauri.local/get_proxy_config_for_app", () =>
        HttpResponse.json({
          appType: "codex",
          enabled: false,
          autoFailoverEnabled: false,
          capacityRetryEnabled: false,
          maxRetries: 0,
        }),
      ),
      http.post("http://tauri.local/get_auto_failover_enabled", () =>
        HttpResponse.json(false),
      ),
    );
    const { default: App } = await import("@/App");
    renderApp(App);
    const navigation = screen.getByRole("navigation", { name: "Main pages" });
    const shutdownButton = within(navigation).getByRole("button", {
      name: "Codex Shutdown",
    });

    await userEvent.click(shutdownButton);

    expect(shutdownButton).toHaveAttribute("aria-current", "page");
    await waitFor(() => expect(screen.getByText("Disarmed")).toBeVisible());
    expect(localStorage.getItem("cc-switch-last-view")).toBe("codexShutdown");

    await userEvent.click(
      within(navigation).getByRole("button", { name: "Providers" }),
    );
    expect(
      within(navigation).getByRole("button", { name: "Providers" }),
    ).toHaveAttribute("aria-current", "page");
  });

  it("opens the cockpit from Settings independent of the selected app", async () => {
    setSettings({ firstRunNoticeConfirmed: true, language: "en" });
    mockRequestHealthReads();
    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-claude"));
    const user = userEvent.setup();

    const pagination = screen.getByRole("navigation", { name: "Main pages" });
    expect(
      within(pagination).getByRole("button", { name: "Providers" }),
    ).toHaveAttribute("aria-current", "page");
    await user.click(
      within(screen.getByRole("group", { name: "Navigation" })).getByRole(
        "button",
        { name: "Settings" },
      ),
    );
    await user.click(
      await screen.findByRole("tab", { name: "Request Health Settings" }),
    );
    await user.click(
      await screen.findByRole("button", { name: "Open Cockpit Dashboard" }),
    );
    expect(
      await screen.findByRole("heading", { name: "Operations overview" }),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("codex-router-workspace")).toBeNull();
    await user.click(
      within(screen.getByRole("navigation", { name: "Main pages" })).getByRole(
        "button",
        { name: "Providers" },
      ),
    );
    await waitFor(() =>
      expect(screen.getByTestId("provider-list")).toHaveTextContent("claude-1"),
    );
  });

  it("opens watchdog diagnostics from Connections & recovery and returns to the recovery settings", async () => {
    setSettings({ firstRunNoticeConfirmed: true, language: "en" });
    mockRequestHealthReads();
    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-claude"));
    const user = userEvent.setup();
    await user.click(
      within(screen.getByRole("group", { name: "Navigation" })).getByRole(
        "button",
        { name: "Settings" },
      ),
    );
    await user.click(
      await screen.findByRole("tab", { name: "Connections & recovery" }),
    );
    await user.click(
      await screen.findByRole("button", { name: "Open watchdog diagnostics" }),
    );
    const watchdog = await screen.findByRole("heading", {
      name: "Watchdog and proxy health",
    });
    await waitFor(() => expect(watchdog).toHaveFocus());
    await user.click(
      screen.getByRole("button", { name: "Crash recovery settings" }),
    );
    const recovery = await screen.findByRole("tabpanel", {
      name: "Connections & recovery",
    });
    await waitFor(() =>
      expect(
        within(recovery).getByRole("switch", {
          name: "Auto-recover from crashes (watchdog)",
        }),
      ).toBeVisible(),
    );
  });

  it("keeps the cockpit reachable from the header when Codex providers cannot load", async () => {
    setSettings({ firstRunNoticeConfirmed: true });
    const getProviders = providersApi.getAll;
    const read = vi
      .spyOn(providersApi, "getAll")
      .mockImplementation((app) =>
        app === "codex"
          ? Promise.reject(new Error("inventory unavailable"))
          : getProviders(app),
      );
    mockRequestHealthReads();
    try {
      const { default: App } = await import("@/App");
      renderApp(App);
      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(
          screen.getByText(/inventory unavailable/).closest('[role="alert"]'),
        ).toBeVisible(),
      );
      fireEvent.click(
        await screen.findByRole("button", {
          name: "Open stream retry activity",
        }),
      );
      await screen.findByRole("heading", { name: "Operations overview" });
      fireEvent.click(
        screen.getByText("Proxy request logs", {
          selector: "summary",
        }),
      );

      await waitFor(() => {
        expect(
          screen.getByRole("heading", { name: "Operations overview" }),
        ).toBeVisible();
        expect(
          screen.getByRole("heading", { name: "Proxy request logs" }),
        ).toBeVisible();
      });
      expect(
        screen.queryByTestId("codex-router-workspace"),
      ).not.toBeInTheDocument();
    } finally {
      read.mockRestore();
    }
  });

  it("shows the recovery ribbon only on the Codex Providers page", async () => {
    setSettings({ firstRunNoticeConfirmed: true });
    server.use(
      http.post("http://tauri.local/get_codex_usage_limit_resume_count", () =>
        HttpResponse.json({
          count: 0,
          complete: false,
          scanState: "unverified",
          scanError: "desktopNotLinked",
        }),
      ),
    );
    const { default: App } = await import("@/App");
    const { container } = renderApp(App);
    const header = container.querySelector("header")!;
    const dragBarHeight = Number.parseInt(header.style.top, 10);
    const recoveryRegion = { name: "Codex session recovery" };

    expect(screen.queryByRole("region", recoveryRegion)).toBeNull();
    expect(screen.queryByTestId("codex-usage-limit-resume-button")).toBeNull();
    expect(header).toHaveStyle({ height: "64px" });
    expect(header.parentElement).toHaveStyle({
      paddingTop: `${dragBarHeight + 64}px`,
    });

    fireEvent.click(screen.getByText("switch-codex"));
    expect(screen.getByRole("region", recoveryRegion)).toBeVisible();
    expect(
      within(screen.getByRole("region", recoveryRegion)).getByText(
        "Codex session recovery",
      ),
    ).toBeInTheDocument();
    expect(
      await within(screen.getByRole("region", recoveryRegion)).findByText(
        "Codex Desktop needs linking",
      ),
    ).toBeVisible();
    expect(header).toHaveStyle({ height: "136px" });
    expect(header.parentElement).toHaveStyle({
      paddingTop: `${dragBarHeight + 136}px`,
    });
    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "codex-1",
      ),
    );

    fireEvent.click(screen.getByTitle("Codex usage and reset credits"));

    await waitFor(() =>
      expect(screen.getByTestId("codex-usage-page")).toBeInTheDocument(),
    );
    expect(screen.queryByRole("region", recoveryRegion)).toBeNull();
    expect(screen.queryByTestId("codex-usage-limit-resume-button")).toBeNull();
    expect(header).toHaveStyle({ height: "64px" });
    expect(header.parentElement).toHaveStyle({
      paddingTop: `${dragBarHeight + 64}px`,
    });

    fireEvent.click(
      within(screen.getByRole("group", { name: "Navigation" })).getByRole(
        "button",
      ),
    );
    expect(screen.getByRole("region", recoveryRegion)).toBeVisible();
    expect(header).toHaveStyle({ height: "136px" });
  }, 15_000);

  it("sends Continue to verified Codex main chats with proxy and Stream Retry off", async () => {
    setSettings({ enableLocalProxy: false, streamRetryMode: "off" });
    let eligibility = {
      count: 2,
      complete: false,
      scanState: "incomplete",
      bulkRecovery: { detectedCount: 2, loadableCount: 0, readyCount: 2 },
    };
    const resumeRequests: unknown[] = [];
    server.use(
      http.post("http://tauri.local/get_codex_usage_limit_resume_count", () =>
        HttpResponse.json(eligibility),
      ),
      http.post(
        "http://tauri.local/resume_codex_recoverable_turns",
        async ({ request }) => {
          resumeRequests.push(await request.json());
          eligibility = {
            count: 0,
            complete: true,
            scanState: "complete",
            bulkRecovery: { detectedCount: 0, loadableCount: 0, readyCount: 0 },
          };
          return HttpResponse.json({
            candidateCount: 3,
            submitted: 2,
            deferred: 0,
            skipped: 1,
            uncertain: 0,
            blockers: { binding_changed: 1 },
          });
        },
      ),
    );

    const { default: App } = await import("@/App");
    renderApp(App);
    fireEvent.click(screen.getByText("switch-codex"));
    expect(
      screen.getByTestId("codex-usage-limit-resume-row"),
    ).toBeInTheDocument();
    const resumeButton = screen.getByTestId("codex-usage-limit-resume-button");
    await waitFor(() =>
      expect(resumeButton).toHaveAccessibleName("Retry all eligible"),
    );
    expect(
      screen.getByTestId("codex-usage-limit-resume-status-text"),
    ).toHaveTextContent(/^Incomplete$/);
    expect(screen.getByText("2 eligible")).toBeVisible();
    expect(resumeButton).toBeEnabled();
    expect(document.querySelector("header")).toHaveStyle({ height: "136px" });
    expect(screen.getByTestId("codex-usage-limit-resume-row")).toHaveStyle({
      height: "72px",
    });
    expect(
      screen.getByTestId("codex-usage-limit-resume-control").parentElement,
    ).toHaveClass("h-full");
    expect(screen.getByTestId("codex-usage-limit-resume-row")).toContainElement(
      resumeButton,
    );
    expect(
      screen.getByTestId("stream-retry-header-toggle"),
    ).not.toContainElement(resumeButton);

    fireEvent.click(resumeButton);

    await waitFor(() =>
      expect(resumeButton).toHaveTextContent("No eligible chats"),
    );
    expect(resumeButton).toBeDisabled();
    expect(resumeRequests).toEqual([{}]);
    fireEvent.click(screen.getByTestId("codex-usage-limit-details-button"));
    expect(
      await screen.findByText(
        "Continue sent to 2 of 3 main chats. Skipped 1, deferred 0, unconfirmed 0.",
      ),
    ).toBeVisible();
    expect(
      screen.getByText("Reasons: Turn or chat settings changed (1)"),
    ).toBeVisible();
  });

  it.each([
    { scenario: "without drift", failFirstRead: false },
    {
      scenario: "after retrying a failed configuration read",
      failFirstRead: true,
    },
  ])(
    "opens the persistent Codex status and repair entry $scenario",
    async ({ failFirstRead }) => {
      let manualConfigReads = 0;
      server.use(
        http.post(
          "http://tauri.local/inspect_codex_config_consistency",
          async ({ request }) => {
            const body = (await request.json()) as {
              includeAcknowledged: boolean;
            };
            if (body.includeAcknowledged) {
              manualConfigReads += 1;
              if (failFirstRead && manualConfigReads === 1) {
                return HttpResponse.json("Synthetic backend detail", {
                  status: 500,
                });
              }
            }
            return HttpResponse.json({
              state: "consistent",
              providerId: "codex-1",
              expectedFingerprint: "expected",
              actualFingerprint: "actual",
              changedKeys: [],
              reason: null,
              runtimeActivation: {
                state: "current",
                appServerStartedAt: "2026-09-02T01:00:00+08:00",
                configModifiedAt: "2026-09-02T00:59:00+08:00",
                reason: null,
              },
            });
          },
        ),
        http.post("http://tauri.local/inspect_codex_runtime_refresh", () =>
          HttpResponse.json({
            supported: true,
            canRefresh: true,
            snapshotToken: "status-snapshot",
            desktopProcessCount: 1,
            appServerProcessCount: 1,
            processCount: 2,
            launchTarget: "OpenAI.Codex_2p2nqsd0c76g0!App",
            warning: null,
            paginatedHistory: {
              affectedRolloutCount: 0,
              duplicateOrdinalCount: 0,
              affectedBytes: 0,
              blockedRolloutCount: 0,
              blockedReason: null,
            },
          }),
        ),
      );
      const { default: App } = await import("@/App");
      renderApp(App);

      fireEvent.click(screen.getByText("switch-codex"));
      await waitFor(() =>
        expect(screen.getByTestId("provider-list").textContent).toContain(
          "codex-1",
        ),
      );
      fireEvent.click(screen.getByTitle("Codex status and repair"));

      if (failFirstRead) {
        const retry = await screen.findByRole("button", {
          name: "Check again and retry",
        });
        expect(manualConfigReads).toBe(1);
        expect(screen.getByText("Codex status check failed")).toBeVisible();
        expect(screen.queryByText("Synthetic backend detail")).toBeNull();
        fireEvent.click(retry);
      }

      expect(
        await screen.findByRole("dialog", {
          name: "Codex status and repair",
        }),
      ).toBeInTheDocument();
      expect(manualConfigReads).toBe(failFirstRead ? 2 : 1);
      expect(screen.getByText("Configuration and runtime")).toBeInTheDocument();
      expect(screen.getByText("Paginated history")).toBeInTheDocument();
      expect(
        screen.getByText("History-query compatibility"),
      ).toBeInTheDocument();
    },
  );

  it("shows toast when duplicate cannot load live provider ids", async () => {
    setProviders("openclaw", {
      deepseek: {
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {
          baseUrl: "https://api.deepseek.com",
          apiKey: "test-key",
          api: "openai-completions",
          models: [],
        },
        category: "custom",
        sortIndex: 0,
        createdAt: Date.now(),
      },
    });
    setCurrentProviderId("openclaw", "deepseek");

    const liveIdsSpy = vi
      .spyOn(providersApi, "getOpenClawLiveProviderIds")
      .mockRejectedValueOnce(new Error("broken config"));

    const { default: App } = await import("@/App");
    renderApp(App);

    fireEvent.click(screen.getByText("switch-openclaw"));

    await waitFor(() =>
      expect(screen.getByTestId("provider-list").textContent).toContain(
        "deepseek",
      ),
    );

    fireEvent.click(screen.getByText("duplicate"));

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        expect.stringContaining(
          "Failed to read provider identifiers from config",
        ),
      );
    });

    expect(screen.getByTestId("provider-list").textContent).not.toContain(
      "deepseek-copy",
    );

    liveIdsSpy.mockRestore();
  });

  it("hosts the Skills check-update action in the App toolbar", async () => {
    localStorage.setItem("cc-switch-last-view", "skills");
    const { default: App } = await import("@/App");
    renderApp(App);

    expect(
      screen.queryByRole("region", { name: "Codex session recovery" }),
    ).toBeNull();
    expect(document.querySelector("header")).toHaveStyle({ height: "64px" });

    expect(
      await screen.findByTestId("unified-skills-panel"),
    ).toBeInTheDocument();
    const checkUpdatesButton = await screen.findByRole("button", {
      name: "Check Updates",
    });
    await waitFor(() => expect(checkUpdatesButton).toBeEnabled());

    fireEvent.click(checkUpdatesButton);
    expect(skillsPanelMocks.checkUpdates).toHaveBeenCalledTimes(1);
  });

  it("routes the Skills discover toolbar action through the panel guard", async () => {
    localStorage.setItem("cc-switch-last-view", "skills");
    const { default: App } = await import("@/App");
    renderApp(App);

    expect(
      await screen.findByTestId("unified-skills-panel"),
    ).toBeInTheDocument();
    fireEvent.click(
      await screen.findByRole("button", {
        name: "Discover Skills",
      }),
    );

    expect(skillsPanelMocks.openDiscovery).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("unified-skills-panel")).toBeInTheDocument();
  });
});
