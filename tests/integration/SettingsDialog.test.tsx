import React, { Suspense } from "react";
import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
} from "@tanstack/react-query";
import { render, screen, waitFor, fireEvent } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { http, HttpResponse } from "msw";
import { SettingsPage } from "@/components/settings/SettingsPage";
import type { Settings } from "@/types";
import type { RequestHealthConfig } from "@/types/proxy";
import {
  resetProviderState,
  getSettings,
  setSettings,
  getAppConfigDirOverride,
} from "../msw/state";
import { server } from "../msw/server";

const toastSuccessMock = vi.fn();
const toastErrorMock = vi.fn();
const toastWarningMock = vi.fn();

vi.mock("sonner", () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccessMock(...args),
    error: (...args: unknown[]) => toastErrorMock(...args),
    warning: (...args: unknown[]) => toastWarningMock(...args),
  },
}));

vi.mock("@/components/ui/dialog", () => ({
  Dialog: ({ open, children }: any) =>
    open ? <div data-testid="dialog-root">{children}</div> : null,
  DialogContent: ({ children }: any) => <div>{children}</div>,
  DialogHeader: ({ children }: any) => <div>{children}</div>,
  DialogFooter: ({ children }: any) => <div>{children}</div>,
  DialogTitle: ({ children }: any) => <h2>{children}</h2>,
  DialogDescription: ({ children }: any) => <div>{children}</div>,
}));

const TabsContext = React.createContext<{
  value: string;
  onValueChange?: (value: string) => void;
}>({
  value: "general",
});

vi.mock("@/components/ui/tabs", () => {
  return {
    Tabs: ({ value, onValueChange, children }: any) => (
      <TabsContext.Provider value={{ value, onValueChange }}>
        {children}
      </TabsContext.Provider>
    ),
    TabsList: ({ children }: any) => <div>{children}</div>,
    TabsTrigger: ({ value, children }: any) => {
      const ctx = React.useContext(TabsContext);
      return (
        <button type="button" onClick={() => ctx.onValueChange?.(value)}>
          {children}
        </button>
      );
    },
    TabsContent: ({ value, children }: any) => {
      const ctx = React.useContext(TabsContext);
      return ctx.value === value ? (
        <div data-testid={`tab-${value}`}>{children}</div>
      ) : null;
    },
  };
});

vi.mock("@/components/settings/LanguageSettings", () => ({
  LanguageSettings: ({ value, onChange }: any) => (
    <div>
      <span>language:{value}</span>
      <button onClick={() => onChange("en")}>change-language</button>
    </div>
  ),
}));

vi.mock("@/components/settings/ThemeSettings", () => ({
  ThemeSettings: () => <div data-testid="theme-settings">theme</div>,
}));

vi.mock("@/components/settings/WindowSettings", () => ({
  WindowSettings: ({ onChange }: any) => (
    <button onClick={() => onChange({ minimizeToTrayOnClose: false })}>
      window-settings
    </button>
  ),
}));

vi.mock("@/components/settings/DirectorySettings", async () => {
  const actual = await vi.importActual<
    typeof import("@/components/settings/DirectorySettings")
  >("@/components/settings/DirectorySettings");
  return actual;
});

vi.mock("@/components/settings/ImportExportSection", () => ({
  ImportExportSection: ({
    status,
    selectedFile,
    errorMessage,
    isImporting,
    onSelectFile,
    onImport,
    onExport,
    onClear,
  }: any) => (
    <div>
      <div data-testid="import-status">{status}</div>
      <div data-testid="selected-file">{selectedFile || "none"}</div>
      <button onClick={onSelectFile}>settings.selectConfigFile</button>
      <button onClick={onImport} disabled={!selectedFile || isImporting}>
        {isImporting ? "settings.importing" : "settings.import"}
      </button>
      <button onClick={onExport}>settings.exportConfig</button>
      <button onClick={onClear}>common.clear</button>
      {errorMessage ? <span>{errorMessage}</span> : null}
    </div>
  ),
}));

vi.mock("@/components/settings/AboutSection", () => ({
  AboutSection: ({ isPortable }: any) => <div>about:{String(isPortable)}</div>,
}));

const renderDialog = (
  props?: Partial<React.ComponentProps<typeof SettingsPage>>,
  client = new QueryClient(),
) => {
  const view = render(
    <QueryClientProvider client={client}>
      <Suspense fallback={<div data-testid="loading">loading</div>}>
        <SettingsPage open onOpenChange={() => {}} {...props} />
      </Suspense>
    </QueryClientProvider>,
  );
  return { ...view, client };
};

beforeEach(() => {
  resetProviderState();
  toastSuccessMock.mockReset();
  toastErrorMock.mockReset();
  toastWarningMock.mockReset();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("SettingsPage integration", () => {
  it.each(["general", "advanced"])(
    "shows a recoverable initial settings load failure in %s without writing defaults",
    async (defaultTab) => {
      setSettings({ language: "ja" });
      const storedSettings = getSettings();
      const errorDetail = "internal diagnostic text";
      let attempts = 0;
      let finishLoad!: () => void;
      const pendingLoad = new Promise<void>((resolve) => {
        finishLoad = resolve;
      });
      const saveSettings = vi.fn();
      server.use(
        http.post("http://tauri.local/get_settings", async () => {
          attempts += 1;
          if (attempts === 1) {
            return new HttpResponse(errorDetail, { status: 503 });
          }
          await pendingLoad;
          return HttpResponse.json(storedSettings);
        }),
        http.post("http://tauri.local/save_settings", () => {
          saveSettings();
          return HttpResponse.json(true);
        }),
      );
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      });
      renderDialog({ defaultTab }, client);

      try {
        const alert = await screen.findByRole("alert");
        expect(alert).toHaveTextContent("settings.loadFailed");
        expect(screen.queryByText(errorDetail)).not.toBeInTheDocument();
        expect(
          screen.queryByRole("button", { name: "common.save" }),
        ).not.toBeInTheDocument();
        expect(attempts).toBe(1);
        const retry = screen.getByRole("button", { name: "settings.retry" });
        expect(retry).toBeEnabled();
        fireEvent.click(retry);
        await waitFor(() => {
          expect(attempts).toBe(2);
          expect(
            screen.getByRole("button", { name: "settings.retry" }),
          ).toBeDisabled();
        });
      } finally {
        finishLoad();
      }

      if (defaultTab === "advanced") {
        await screen.findByText("settings.advanced.configDir.title");
        fireEvent.click(screen.getByText("settings.tabGeneral"));
      }
      expect(await screen.findByText("language:ja")).toBeInTheDocument();
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expect(saveSettings).not.toHaveBeenCalled();
      expect(getSettings()).toEqual(storedSettings);
    },
  );

  it("keeps loaded form content when a background settings refresh fails", async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderDialog({ defaultTab: "general" }, client);
    await screen.findByText("language:zh");

    server.use(
      http.post("http://tauri.local/get_settings", () => {
        return new HttpResponse("offline", { status: 503 });
      }),
    );
    await client.refetchQueries({ queryKey: ["settings"], exact: true });
    expect(client.getQueryState(["settings"])?.status).toBe("error");
    expect(screen.getByText("language:zh")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("loads default settings from MSW", async () => {
    renderDialog();

    await waitFor(() =>
      expect(screen.getByText("language:zh")).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.configDir.title"));
    const appInput = await screen.findByPlaceholderText(
      "settings.browsePlaceholderApp",
    );
    expect((appInput as HTMLInputElement).value).toBe("/home/mock/.cc-switch");
  });

  it.each([
    { status: "success", warning: undefined },
    {
      status: "partial-success",
      warning: "Unable to update live configuration",
    },
  ])(
    "refreshes views once after a $status SQL import",
    async ({ status, warning }) => {
      const filePath = "/mock/import-settings.json";
      const importConfig = vi.fn();
      const syncCurrentProvidersLive = vi.fn();
      server.use(
        http.post(
          "http://tauri.local/import_config_from_file",
          async ({ request }) => {
            importConfig(await request.json());
            setSettings({ language: "en" });
            return HttpResponse.json({
              success: true,
              backupId: "backup-123",
              warning,
            });
          },
        ),
        http.post("http://tauri.local/sync_current_providers_live", () => {
          syncCurrentProvidersLive();
          return HttpResponse.json({ success: true });
        }),
      );
      const { client } = renderDialog();
      const inactiveProviderKey = ["providers", "claude"];
      const fetchInactiveProviders = vi.fn(async () => []);
      await client.fetchQuery({
        queryKey: inactiveProviderKey,
        queryFn: fetchInactiveProviders,
      });
      const activeKeys = [
        ["providers", "codex", "current"],
        ["orchestration", "projection"],
        ["db-backups"],
      ];
      const observedViews = activeKeys.map((queryKey) => {
        const fetchView = vi.fn(async () => "restored");
        const observer = new QueryObserver(client, {
          queryKey,
          queryFn: fetchView,
          initialData: "before-import",
          staleTime: Infinity,
        });
        return { fetchView, unsubscribe: observer.subscribe(() => {}) };
      });

      await waitFor(() =>
        expect(screen.getByText("language:zh")).toBeInTheDocument(),
      );

      fireEvent.click(screen.getByText("settings.tabAdvanced"));
      fireEvent.click(screen.getByText("settings.advanced.data.title"));
      fireEvent.click(screen.getByText("settings.selectConfigFile"));
      await waitFor(() =>
        expect(screen.getByTestId("selected-file")).toHaveTextContent(filePath),
      );

      fireEvent.click(screen.getByText("settings.import"));
      await waitFor(() =>
        expect(screen.getByTestId("import-status").textContent).toBe(status),
      );
      expect(importConfig).toHaveBeenCalledOnce();
      expect(importConfig).toHaveBeenCalledWith({ filePath });
      expect(syncCurrentProvidersLive).not.toHaveBeenCalled();
      expect(getSettings().language).toBe("en");
      expect(client.getQueryData<Settings>(["settings"])?.language).toBe("en");
      for (const [
        index,
        { fetchView, unsubscribe },
      ] of observedViews.entries()) {
        unsubscribe();
        expect(fetchView).toHaveBeenCalledOnce();
        expect(client.getQueryData(activeKeys[index])).toBe("restored");
      }
      expect(fetchInactiveProviders).toHaveBeenCalledOnce();
      expect(client.getQueryState(inactiveProviderKey)?.isInvalidated).toBe(
        true,
      );
      if (warning) {
        expect(screen.getByText(warning)).toBeInTheDocument();
        expect(toastWarningMock).toHaveBeenCalledOnce();
        expect(toastWarningMock).toHaveBeenCalledWith(warning, {
          closeButton: true,
        });
        expect(toastSuccessMock).not.toHaveBeenCalled();
      } else {
        expect(toastSuccessMock).toHaveBeenCalledOnce();
        expect(toastWarningMock).not.toHaveBeenCalled();
      }
    },
  );

  it("saves settings and handles restart prompt", async () => {
    renderDialog();

    await waitFor(() =>
      expect(screen.getByText("language:zh")).toBeInTheDocument(),
    );

    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.configDir.title"));
    const appInput = await screen.findByPlaceholderText(
      "settings.browsePlaceholderApp",
    );
    fireEvent.change(appInput, { target: { value: "/custom/app" } });
    fireEvent.click(screen.getByText("common.save"));

    await waitFor(() => expect(toastSuccessMock).toHaveBeenCalled());
    await screen.findByText("settings.restartRequired");
    fireEvent.click(screen.getByText("settings.restartLater"));
    await waitFor(() =>
      expect(
        screen.queryByText("settings.restartRequired"),
      ).not.toBeInTheDocument(),
    );

    expect(getAppConfigDirOverride()).toBe("/custom/app");
  });

  it("allows browsing and resetting directories", async () => {
    renderDialog();

    await waitFor(() =>
      expect(screen.getByText("language:zh")).toBeInTheDocument(),
    );

    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.configDir.title"));

    const browseButtons = screen.getAllByTitle("settings.browseDirectory");
    const resetButtons = screen.getAllByTitle("settings.resetDefault");

    const appInput = (await screen.findByPlaceholderText(
      "settings.browsePlaceholderApp",
    )) as HTMLInputElement;
    expect(appInput.value).toBe("/home/mock/.cc-switch");

    fireEvent.click(browseButtons[0]);
    await waitFor(() =>
      expect(appInput.value).toBe("/home/mock/.cc-switch/picked"),
    );

    fireEvent.click(resetButtons[0]);
    await waitFor(() => expect(appInput.value).toBe("/home/mock/.cc-switch"));

    const claudeInput = (await screen.findByPlaceholderText(
      "settings.browsePlaceholderClaude",
    )) as HTMLInputElement;
    fireEvent.change(claudeInput, { target: { value: "/custom/claude" } });
    await waitFor(() => expect(claudeInput.value).toBe("/custom/claude"));

    fireEvent.click(browseButtons[1]);
    await waitFor(() =>
      expect(claudeInput.value).toBe("/custom/claude/picked"),
    );

    fireEvent.click(resetButtons[1]);
    await waitFor(() => expect(claudeInput.value).toBe("/home/mock/.claude"));
  });

  it("adopts canonical Request Health saves without discarding unsaved Advanced edits", async () => {
    const config: RequestHealthConfig = {
      enabled: true,
      optimizationMode: "diagnose",
      largeRequestThresholdBytes: 384 * 1024,
      maxCodexInputTokens: 200_000,
      reviewTimeoutSeconds: 60,
      reviewMode: "off",
      summarizeAndRestartEnabled: false,
      windowsNotificationsEnabled: false,
      windowsNotificationSnoozeHours: 4,
      windowsNotificationsSnoozedUntilMs: null,
    };
    setSettings({ requestHealth: config });
    const saveRequestHealth = vi.fn();
    const fullSave = vi.fn();
    const snoozedUntil = 123_456_789;
    server.use(
      http.post("http://tauri.local/get_request_health_diagnostics", () =>
        HttpResponse.json({
          config: getSettings().requestHealth,
          diagnostics: [],
        }),
      ),
      http.post(
        "http://tauri.local/save_request_health_settings",
        async ({ request }) => {
          const { config: submitted } = (await request.json()) as {
            config: RequestHealthConfig;
          };
          saveRequestHealth(submitted);
          const canonical = {
            ...submitted,
            windowsNotificationsSnoozedUntilMs: snoozedUntil,
          };
          setSettings({ requestHealth: canonical });
          return HttpResponse.json(canonical);
        },
      ),
      http.post("http://tauri.local/save_settings", async ({ request }) => {
        const { settings } = (await request.json()) as { settings: Settings };
        fullSave(settings);
        setSettings({
          ...settings,
          requestHealth: getSettings().requestHealth,
        });
        return HttpResponse.json(true);
      }),
    );
    renderDialog();
    await screen.findByText("language:zh");
    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.configDir.title"));
    const initialInput = await screen.findByPlaceholderText(
      "settings.browsePlaceholderClaude",
    );
    fireEvent.change(initialInput, {
      target: { value: "/unsaved/claude-directory" },
    });

    fireEvent.click(screen.getByText("settings.tabRequestHealthSettings"));
    const threshold = await screen.findByRole("spinbutton", {
      name: "settings.requestHealth.threshold",
    });
    fireEvent.change(threshold, { target: { value: "512" } });
    fireEvent.click(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    );
    await waitFor(() => expect(saveRequestHealth).toHaveBeenCalledOnce());
    await screen.findByText("settings.requestHealth.saved");
    expect(fullSave).not.toHaveBeenCalled();

    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.configDir.title"));
    const preservedInput = await screen.findByPlaceholderText(
      "settings.browsePlaceholderClaude",
    );
    expect(preservedInput).toHaveValue("/unsaved/claude-directory");
    fireEvent.click(screen.getByText("common.save"));
    await waitFor(() => expect(fullSave).toHaveBeenCalledOnce());
    expect(fullSave).toHaveBeenCalledWith(
      expect.objectContaining({
        claudeConfigDir: "/unsaved/claude-directory",
        requestHealth: expect.objectContaining({
          largeRequestThresholdBytes: 512 * 1024,
          windowsNotificationsSnoozedUntilMs: snoozedUntil,
        }),
      }),
    );
  });

  it("acknowledges disabled Request Health before an unrelated General autosave", async () => {
    const config: RequestHealthConfig = {
      enabled: true,
      optimizationMode: "safe",
      largeRequestThresholdBytes: 384 * 1024,
      maxCodexInputTokens: 200_000,
      reviewTimeoutSeconds: 60,
      reviewMode: "first_large_request",
      summarizeAndRestartEnabled: true,
      windowsNotificationsEnabled: true,
      windowsNotificationSnoozeHours: 4,
      windowsNotificationsSnoozedUntilMs: null,
    };
    setSettings({ requestHealth: config });
    const fullSave = vi.fn();
    server.use(
      http.post("http://tauri.local/get_request_health_diagnostics", () =>
        HttpResponse.json({
          config: getSettings().requestHealth,
          diagnostics: [],
        }),
      ),
      http.post("http://tauri.local/save_settings", async ({ request }) => {
        const { settings } = (await request.json()) as { settings: Settings };
        fullSave(settings);
        setSettings({
          ...settings,
          requestHealth: getSettings().requestHealth,
        });
        return HttpResponse.json(true);
      }),
    );
    const first = renderDialog();
    await screen.findByText("language:zh");
    fireEvent.click(screen.getByText("settings.tabRequestHealthSettings"));
    fireEvent.click(
      await screen.findByRole("checkbox", {
        name: "settings.requestHealth.enabled",
      }),
    );
    await screen.findByText("settings.requestHealth.saved");

    fireEvent.click(screen.getByText("settings.tabGeneral"));
    fireEvent.click(await screen.findByText("window-settings"));
    await waitFor(() => expect(fullSave).toHaveBeenCalledOnce());
    expect(fullSave).toHaveBeenCalledWith(
      expect.objectContaining({
        requestHealth: expect.objectContaining({ enabled: false }),
      }),
    );
    expect(getSettings().requestHealth?.enabled).toBe(false);

    first.unmount();
    renderDialog({ defaultTab: "request-health" });
    expect(
      await screen.findByRole("checkbox", {
        name: "settings.requestHealth.enabled",
      }),
    ).not.toBeChecked();
  });

  it("opens Cockpit Dashboard even when Request Health settings failed to load", async () => {
    const openCockpitDashboard = vi.fn();
    server.use(
      http.post(
        "http://tauri.local/get_request_health_diagnostics",
        () => new HttpResponse("offline", { status: 503 }),
      ),
    );
    renderDialog({
      defaultTab: "request-health",
      onOpenCockpitDashboard: openCockpitDashboard,
    });
    await screen.findByText("settings.requestHealth.loadFailed");

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.requestHealth.openDashboard",
      }),
    );
    expect(openCockpitDashboard).toHaveBeenCalledOnce();
    expect(openCockpitDashboard).toHaveBeenCalledWith();
  });

  it("recovers from an initial Request Health load failure using Retry", async () => {
    let attempts = 0;
    server.use(
      http.post("http://tauri.local/get_request_health_diagnostics", () => {
        attempts += 1;
        if (attempts === 1) {
          return new HttpResponse("offline", { status: 503 });
        }
        return HttpResponse.json({
          config: {
            enabled: true,
            optimizationMode: "diagnose",
            largeRequestThresholdBytes: 384 * 1024,
            maxCodexInputTokens: 200_000,
            reviewTimeoutSeconds: 60,
            reviewMode: "off",
            summarizeAndRestartEnabled: false,
            windowsNotificationsEnabled: false,
            windowsNotificationSnoozeHours: 4,
            windowsNotificationsSnoozedUntilMs: null,
          } satisfies RequestHealthConfig,
          diagnostics: [],
        });
      }),
    );
    renderDialog({ defaultTab: "request-health" });
    await screen.findByText("settings.requestHealth.loadFailed");
    expect(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    ).toBeDisabled();

    fireEvent.click(
      screen.getByRole("button", { name: "settings.requestHealth.retry" }),
    );
    await screen.findByRole("checkbox", {
      name: "settings.requestHealth.enabled",
    });
    expect(
      screen.getByRole("button", { name: "settings.requestHealth.save" }),
    ).toBeEnabled();
    expect(
      screen.queryByText("settings.requestHealth.loadFailed"),
    ).not.toBeInTheDocument();
    expect(attempts).toBe(2);
  });

  it("notifies when export fails", async () => {
    renderDialog();

    await waitFor(() =>
      expect(screen.getByText("language:zh")).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByText("settings.tabAdvanced"));
    fireEvent.click(screen.getByText("settings.advanced.data.title"));

    server.use(
      http.post("http://tauri.local/save_file_dialog", () =>
        HttpResponse.json(null),
      ),
    );
    fireEvent.click(screen.getByText("settings.exportConfig"));

    await waitFor(() => expect(toastErrorMock).toHaveBeenCalled());
    const cancelMessage = toastErrorMock.mock.calls.at(-1)?.[0] as string;
    expect(cancelMessage).toMatch(
      /settings\.selectFileFailed|请选择.*保存路径/,
    );

    toastErrorMock.mockClear();

    server.use(
      http.post("http://tauri.local/save_file_dialog", () =>
        HttpResponse.json("/mock/export-settings.json"),
      ),
      http.post("http://tauri.local/export_config_to_file", () =>
        HttpResponse.json({ success: false, message: "disk-full" }),
      ),
    );

    fireEvent.click(screen.getByText("settings.exportConfig"));

    await waitFor(() => expect(toastErrorMock).toHaveBeenCalled());
    const exportMessage = toastErrorMock.mock.calls.at(-1)?.[0] as string;
    expect(exportMessage).toContain("disk-full");
    expect(toastSuccessMock).not.toHaveBeenCalled();
  });
});
