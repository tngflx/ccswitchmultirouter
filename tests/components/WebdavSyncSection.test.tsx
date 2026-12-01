import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import "@testing-library/jest-dom";
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";

import { WebdavSyncSection } from "@/components/settings/WebdavSyncSection";
import type { S3SyncSettings, WebDavSyncSettings } from "@/types";

const toastSuccessMock = vi.fn();
const toastErrorMock = vi.fn();
const toastWarningMock = vi.fn();
const toastInfoMock = vi.fn();

vi.mock("sonner", () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccessMock(...args),
    error: (...args: unknown[]) => toastErrorMock(...args),
    warning: (...args: unknown[]) => toastWarningMock(...args),
    info: (...args: unknown[]) => toastInfoMock(...args),
  },
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

vi.mock("@/components/ui/button", () => ({
  Button: ({ children, ...props }: any) => (
    <button {...props}>{children}</button>
  ),
}));

vi.mock("@/components/ui/input", () => ({
  Input: (props: any) => <input {...props} />,
}));

vi.mock("@/components/ui/switch", () => ({
  Switch: ({ checked, onCheckedChange, ...props }: any) => (
    <button
      role="switch"
      aria-checked={checked}
      onClick={() => onCheckedChange?.(!checked)}
      {...props}
    />
  ),
}));

vi.mock("@/components/ui/select", () => ({
  Select: ({ value, onValueChange, children }: any) => (
    <select
      data-testid="webdav-preset-select"
      value={value}
      onChange={(event) => onValueChange?.(event.target.value)}
    >
      {children}
    </select>
  ),
  SelectTrigger: ({ children }: any) => <>{children}</>,
  SelectValue: () => null,
  SelectContent: ({ children }: any) => <>{children}</>,
  SelectItem: ({ value, children }: any) => (
    <option value={value}>{children}</option>
  ),
}));

vi.mock("@/components/ui/dialog", () => ({
  Dialog: ({ open, children }: any) => (open ? <div>{children}</div> : null),
  DialogContent: ({ children }: any) => <div>{children}</div>,
  DialogDescription: ({ children }: any) => <div>{children}</div>,
  DialogFooter: ({ children }: any) => <div>{children}</div>,
  DialogHeader: ({ children }: any) => <div>{children}</div>,
  DialogTitle: ({ children }: any) => <h2>{children}</h2>,
}));

const { settingsApiMock } = vi.hoisted(() => ({
  settingsApiMock: {
    webdavTestConnection: vi.fn(),
    webdavSyncSaveSettings: vi.fn(),
    webdavSyncFetchRemoteInfo: vi.fn(),
    webdavSyncUpload: vi.fn(),
    webdavSyncDownload: vi.fn(),
    s3TestConnection: vi.fn(),
    s3SyncSaveSettings: vi.fn(),
    s3SyncFetchRemoteInfo: vi.fn(),
    s3SyncUpload: vi.fn(),
    s3SyncDownload: vi.fn(),
  },
}));

const loadPresetCatalogMock = vi.hoisted(() => vi.fn());

vi.mock("@/lib/api", () => ({
  settingsApi: settingsApiMock,
}));

vi.mock("@/lib/presetCatalog", () => ({
  loadPresetCatalog: loadPresetCatalogMock,
}));

const baseConfig: WebDavSyncSettings = {
  enabled: true,
  baseUrl: "https://dav.example.com/dav/",
  username: "alice",
  password: "secret",
  remoteRoot: "cc-switch-sync",
  profile: "default",
  autoSync: false,
  status: {},
};

const baseS3Config: S3SyncSettings = {
  enabled: true,
  autoSync: false,
  region: "us-east-1",
  bucket: "test-sync-bucket",
  accessKeyId: "test-access-key",
  secretAccessKey: "",
  profile: "default",
  status: {},
};

const remoteSnapshot = {
  deviceName: "My MacBook",
  createdAt: "2026-02-01T10:00:00Z",
  snapshotId: "snapshot-1",
  manifestRevision: "current:manifest-1",
  version: 2,
  compatible: true,
  artifacts: ["db.sql", "skills.zip"],
};

function renderSection(config?: WebDavSyncSettings) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  });
  const view = render(
    <QueryClientProvider client={client}>
      <WebdavSyncSection config={config} />
    </QueryClientProvider>,
  );
  return { ...view, client };
}

function renderWithActiveQueries(transport: "webdav" | "s3") {
  const client = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  });
  const initialSettings = {
    webdavSync: {
      ...baseConfig,
      password: "",
      enabled: transport === "webdav",
    },
    s3Sync: { ...baseS3Config, enabled: transport === "s3" },
  };
  const fetchSettings = vi.fn(async () => initialSettings);
  const fetchBackups = vi.fn(async () => ["backup"]);
  const fetchProviders = vi.fn(async () => ["provider"]);

  function SettingsWithActiveQueries() {
    const { data } = useQuery({
      queryKey: ["settings"],
      queryFn: fetchSettings,
      initialData: initialSettings,
    });
    useQuery({
      queryKey: ["db-backups"],
      queryFn: fetchBackups,
      initialData: [],
    });
    useQuery({
      queryKey: ["providers", "codex"],
      queryFn: fetchProviders,
      initialData: [],
    });
    return (
      <WebdavSyncSection config={data.webdavSync} s3Config={data.s3Sync} />
    );
  }

  render(
    <QueryClientProvider client={client}>
      <SettingsWithActiveQueries />
    </QueryClientProvider>,
  );
  return {
    client,
    initialSettings,
    fetchSettings,
    fetchBackups,
    fetchProviders,
  };
}

describe("WebdavSyncSection", () => {
  beforeEach(() => {
    toastSuccessMock.mockReset();
    toastErrorMock.mockReset();
    toastWarningMock.mockReset();
    toastInfoMock.mockReset();
    settingsApiMock.webdavTestConnection.mockReset();
    settingsApiMock.webdavSyncSaveSettings.mockReset();
    settingsApiMock.webdavSyncFetchRemoteInfo.mockReset();
    settingsApiMock.webdavSyncUpload.mockReset();
    settingsApiMock.webdavSyncDownload.mockReset();
    loadPresetCatalogMock.mockReset();

    settingsApiMock.webdavSyncSaveSettings.mockResolvedValue({ success: true });
    settingsApiMock.webdavTestConnection.mockResolvedValue({
      success: true,
      message: "ok",
    });
    settingsApiMock.webdavSyncFetchRemoteInfo.mockResolvedValue(remoteSnapshot);
    settingsApiMock.webdavSyncUpload.mockResolvedValue({ status: "uploaded" });
    settingsApiMock.webdavSyncDownload.mockResolvedValue({
      status: "downloaded",
      presetTableRestored: false,
    });
  });

  describe.each(["webdav", "s3"] as const)("%s query refresh", (transport) => {
    const settingsKey = `${transport}Sync` as const;
    const translationKey = `settings.${settingsKey}`;
    const otherTransport = transport === "webdav" ? "s3" : "webdav";
    const otherSettingsKey = `${otherTransport}Sync` as const;
    const saveOtherSettings =
      settingsApiMock[`${otherTransport}SyncSaveSettings`];
    const testConnection = settingsApiMock[`${transport}TestConnection`];
    const saveSettings = settingsApiMock[`${transport}SyncSaveSettings`];
    const fetchRemote = settingsApiMock[`${transport}SyncFetchRemoteInfo`];
    const upload = settingsApiMock[`${transport}SyncUpload`];
    const download = settingsApiMock[`${transport}SyncDownload`];

    beforeEach(() => {
      testConnection.mockReset().mockResolvedValue({ success: true });
      saveSettings.mockReset().mockResolvedValue({ success: true });
      saveOtherSettings.mockReset().mockResolvedValue({ success: true });
      fetchRemote.mockReset().mockResolvedValue(remoteSnapshot);
      upload.mockReset().mockResolvedValue({ status: "uploaded" });
      download.mockReset().mockResolvedValue({
        status: "downloaded",
        presetTableRestored: false,
      });
    });

    it("refreshes settings after saving while other active queries stay cached", async () => {
      const { initialSettings, fetchSettings, fetchBackups, fetchProviders } =
        renderWithActiveQueries(transport);
      fetchSettings.mockResolvedValueOnce({
        ...initialSettings,
        [settingsKey]: {
          ...initialSettings[settingsKey],
          profile: "persisted",
        },
      });
      const profile = screen.getByPlaceholderText("default");
      fireEvent.change(profile, { target: { value: "edited" } });

      fireEvent.click(
        screen.getByRole("button", { name: `${translationKey}.save` }),
      );

      await waitFor(() => expect(profile).toHaveValue("persisted"));
      expect(saveSettings).toHaveBeenCalledWith(
        expect.objectContaining({ profile: "edited" }),
        false,
      );
      expect(fetchSettings).toHaveBeenCalledTimes(1);
      expect(fetchBackups).not.toHaveBeenCalled();
      expect(fetchProviders).not.toHaveBeenCalled();
    });

    it("refreshes sync status after uploading while other active queries stay cached", async () => {
      const { initialSettings, fetchSettings, fetchBackups, fetchProviders } =
        renderWithActiveQueries(transport);
      fetchSettings.mockResolvedValueOnce({
        ...initialSettings,
        [settingsKey]: {
          ...initialSettings[settingsKey],
          status: { lastSyncAt: 1_770_000_000 },
        },
      });
      expect(
        screen.queryByText(`${translationKey}.lastSync`),
      ).not.toBeInTheDocument();

      fireEvent.click(
        screen.getByRole("button", { name: `${translationKey}.upload` }),
      );
      fireEvent.click(
        await screen.findByRole("button", {
          name: `${translationKey}.confirmUpload.confirm`,
        }),
      );

      expect(
        await screen.findByText(`${translationKey}.lastSync`),
      ).toBeInTheDocument();
      expect(fetchRemote).toHaveBeenCalledTimes(1);
      expect(upload).toHaveBeenCalledTimes(1);
      expect(fetchSettings).toHaveBeenCalledTimes(1);
      expect(fetchBackups).not.toHaveBeenCalled();
      expect(fetchProviders).not.toHaveBeenCalled();
    });

    it.each([
      { presetTableRestored: false, warning: undefined },
      { presetTableRestored: true, warning: "Live configuration sync failed" },
    ])(
      "refreshes active queries once after snapshot restore with presetTableRestored=$presetTableRestored",
      async ({ presetTableRestored, warning }) => {
        if (presetTableRestored) {
          fetchRemote.mockResolvedValueOnce({
            ...remoteSnapshot,
            artifacts: [...remoteSnapshot.artifacts, "preset-table.json"],
          });
        }
        download.mockResolvedValueOnce({
          status: "downloaded",
          presetTableRestored,
          warning,
        });
        const { client, fetchSettings, fetchBackups, fetchProviders } =
          renderWithActiveQueries(transport);
        const invalidateQueries = vi.spyOn(client, "invalidateQueries");

        fireEvent.click(
          screen.getByRole("button", { name: `${translationKey}.download` }),
        );
        fireEvent.click(
          await screen.findByRole("button", {
            name: `${translationKey}.confirmDownload.confirm`,
          }),
        );

        await waitFor(() => {
          expect(fetchSettings).toHaveBeenCalledTimes(1);
          expect(fetchBackups).toHaveBeenCalledTimes(1);
          expect(fetchProviders).toHaveBeenCalledTimes(1);
        });
        expect(fetchRemote).toHaveBeenCalledTimes(1);
        expect(download).toHaveBeenCalledTimes(1);
        expect(download).toHaveBeenCalledWith(remoteSnapshot.manifestRevision);
        expect(invalidateQueries).toHaveBeenCalledTimes(1);
        expect(toastSuccessMock).toHaveBeenCalledWith(
          `${translationKey}.downloadSuccess`,
        );
        expect(loadPresetCatalogMock.mock.calls).toEqual(
          presetTableRestored ? [[true]] : [],
        );
        expect(toastWarningMock.mock.calls).toEqual(
          warning ? [[warning, { closeButton: true }]] : [],
        );
      },
    );

    function selectReplacement() {
      const [syncTypeSelect] = screen.getAllByRole("combobox");
      fireEvent.change(syncTypeSelect, { target: { value: otherTransport } });
      expect(syncTypeSelect).toHaveValue(otherTransport);
      expect(
        screen.queryByRole("button", { name: "common.confirm" }),
      ).toBeNull();
      if (otherTransport === "s3") {
        fireEvent.click(
          screen.getByRole("switch", { name: "settings.s3Sync.enabled" }),
        );
      }
      return screen.getByRole("button", {
        name: `settings.${otherSettingsKey}.save`,
      });
    }

    it("keeps the active transport until the replacement save is confirmed", async () => {
      const {
        client,
        initialSettings,
        fetchSettings,
        fetchBackups,
        fetchProviders,
      } = renderWithActiveQueries(transport);
      const disabledConfig = {
        ...initialSettings[settingsKey],
        enabled: false,
      };
      const enabledConfig = {
        ...initialSettings[otherSettingsKey],
        enabled: true,
      };
      fetchSettings.mockResolvedValueOnce({
        ...initialSettings,
        [settingsKey]: disabledConfig,
        [otherSettingsKey]: enabledConfig,
      });
      const saveButton = selectReplacement();
      expect(saveSettings).not.toHaveBeenCalled();
      expect(saveOtherSettings).not.toHaveBeenCalled();
      expect(fetchSettings).not.toHaveBeenCalled();

      fireEvent.click(saveButton);
      expect(
        screen.getByText(
          otherTransport === "s3"
            ? "settings.s3Sync.mutualExclusionMessage"
            : "settings.s3Sync.mutualExclusionMessageReverse",
        ),
      ).toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "common.cancel" }));
      expect(saveSettings).not.toHaveBeenCalled();
      expect(saveOtherSettings).not.toHaveBeenCalled();
      expect(fetchSettings).not.toHaveBeenCalled();

      fireEvent.click(saveButton);
      fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

      await waitFor(() =>
        expect(client.getQueryData(["settings"])).toHaveProperty(
          otherSettingsKey,
          enabledConfig,
        ),
      );
      expect(saveSettings).not.toHaveBeenCalled();
      expect(saveOtherSettings).toHaveBeenCalledTimes(1);
      expect(saveOtherSettings).toHaveBeenCalledWith(
        expect.objectContaining({ enabled: true }),
        false,
      );
      expect(client.getQueryData(["settings"])).toHaveProperty(
        settingsKey,
        disabledConfig,
      );
      expect(fetchSettings).toHaveBeenCalledTimes(1);
      expect(fetchBackups).not.toHaveBeenCalled();
      expect(fetchProviders).not.toHaveBeenCalled();
    });

    it("keeps the active transport when the replacement save fails", async () => {
      const { client, initialSettings, fetchSettings } =
        renderWithActiveQueries(transport);
      saveOtherSettings.mockRejectedValueOnce(new Error("invalid settings"));
      fireEvent.click(selectReplacement());
      fireEvent.click(screen.getByRole("button", { name: "common.confirm" }));

      await waitFor(() =>
        expect(toastErrorMock).toHaveBeenCalledWith(
          `settings.${otherSettingsKey}.saveFailed`,
        ),
      );
      expect(client.getQueryData(["settings"])).toEqual(initialSettings);
      expect(saveSettings).not.toHaveBeenCalled();
      expect(fetchSettings).not.toHaveBeenCalled();
    });

    it("tests unsaved inputs without saving or refreshing active queries", async () => {
      const { fetchSettings, fetchBackups, fetchProviders } =
        renderWithActiveQueries(transport);
      fireEvent.change(screen.getByPlaceholderText("default"), {
        target: { value: "unsaved" },
      });

      fireEvent.click(
        screen.getByRole("button", { name: `${translationKey}.test` }),
      );

      await waitFor(() =>
        expect(toastSuccessMock).toHaveBeenCalledWith(
          `${translationKey}.testSuccess`,
        ),
      );
      expect(testConnection).toHaveBeenCalledWith(
        expect.objectContaining({ profile: "unsaved" }),
        true,
      );
      expect(saveSettings).not.toHaveBeenCalled();
      expect(fetchSettings).not.toHaveBeenCalled();
      expect(fetchBackups).not.toHaveBeenCalled();
      expect(fetchProviders).not.toHaveBeenCalled();
    });
  });

  it("saves disabled S3 settings without confirming a switch from WebDAV", async () => {
    const { client, initialSettings } = renderWithActiveQueries("webdav");
    settingsApiMock.s3SyncSaveSettings
      .mockReset()
      .mockResolvedValue({ success: true });
    const [syncTypeSelect] = screen.getAllByRole("combobox");
    fireEvent.change(syncTypeSelect, { target: { value: "s3" } });
    fireEvent.click(
      screen.getByRole("button", { name: "settings.s3Sync.save" }),
    );
    expect(screen.queryByRole("button", { name: "common.confirm" })).toBeNull();
    await waitFor(() =>
      expect(toastSuccessMock).toHaveBeenCalledWith(
        "settings.s3Sync.saveAndTestSuccess",
      ),
    );
    expect(settingsApiMock.webdavSyncSaveSettings).not.toHaveBeenCalled();
    expect(settingsApiMock.s3SyncSaveSettings).toHaveBeenCalledTimes(1);
    expect(settingsApiMock.s3SyncSaveSettings).toHaveBeenCalledWith(
      expect.objectContaining({ enabled: false }),
      false,
    );
    expect(client.getQueryData(["settings"])).toEqual(initialSettings);
  });

  it("shows auto sync error callout when last auto sync failed", () => {
    renderSection({
      ...baseConfig,
      status: {
        lastError: "network timeout",
        lastErrorSource: "auto",
      },
    });

    expect(
      screen.getByText("settings.webdavSync.autoSyncLastErrorTitle"),
    ).toBeInTheDocument();
    expect(screen.getByText("network timeout")).toBeInTheDocument();
  });

  it("does not show auto sync error callout for manual sync errors", () => {
    renderSection({
      ...baseConfig,
      status: {
        lastError: "manual upload failed",
        lastErrorSource: "manual",
      },
    });

    expect(
      screen.queryByText("settings.webdavSync.autoSyncLastErrorTitle"),
    ).not.toBeInTheDocument();
  });

  it("does not show auto sync error callout when source is missing", () => {
    renderSection({
      ...baseConfig,
      autoSync: true,
      status: {
        lastError: "legacy error without source",
      },
    });

    expect(
      screen.queryByText("settings.webdavSync.autoSyncLastErrorTitle"),
    ).not.toBeInTheDocument();
  });

  it("shows validation error when saving without base url", async () => {
    renderSection({ ...baseConfig, baseUrl: "" });

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    expect(toastErrorMock).toHaveBeenCalledWith(
      "settings.webdavSync.missingUrl",
    );
    expect(settingsApiMock.webdavSyncSaveSettings).not.toHaveBeenCalled();
  });

  it("reports that the saved settings passed their connection check", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledTimes(1);
    });
    expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        baseUrl: "https://dav.example.com/dav/",
        username: "alice",
        password: "",
        autoSync: false,
      }),
      false,
    );
    await waitFor(() =>
      expect(toastSuccessMock).toHaveBeenCalledWith(
        "settings.webdavSync.saveAndTestSuccess",
      ),
    );
    expect(settingsApiMock.webdavTestConnection).not.toHaveBeenCalled();
  });

  it("shows a connection warning when the settings were saved", async () => {
    settingsApiMock.webdavSyncSaveSettings.mockResolvedValueOnce({
      success: true,
      connectionError: "connection unavailable",
    });
    renderSection(baseConfig);
    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );
    await waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "settings.webdavSync.saveAndTestFailed",
      ),
    );
    expect(toastErrorMock).not.toHaveBeenCalled();
  });

  it("preserves password only for the single post-save refresh", async () => {
    const view = renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledTimes(1);
    });

    view.rerender(
      <QueryClientProvider client={view.client}>
        <WebdavSyncSection config={{ ...baseConfig, password: "" }} />
      </QueryClientProvider>,
    );

    expect(
      (
        screen.getByPlaceholderText(
          "settings.webdavSync.passwordPlaceholder",
        ) as HTMLInputElement
      ).value,
    ).toBe("secret");

    view.rerender(
      <QueryClientProvider client={view.client}>
        <WebdavSyncSection config={{ ...baseConfig, password: "" }} />
      </QueryClientProvider>,
    );

    expect(
      (
        screen.getByPlaceholderText(
          "settings.webdavSync.passwordPlaceholder",
        ) as HTMLInputElement
      ).value,
    ).toBe("");
  });

  it("does not preserve password after a later external config refresh", async () => {
    const view = renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledTimes(1);
    });

    view.rerender(
      <QueryClientProvider client={view.client}>
        <WebdavSyncSection config={{ ...baseConfig, password: "" }} />
      </QueryClientProvider>,
    );

    expect(
      (
        screen.getByPlaceholderText(
          "settings.webdavSync.passwordPlaceholder",
        ) as HTMLInputElement
      ).value,
    ).toBe("secret");

    view.rerender(
      <QueryClientProvider client={view.client}>
        <WebdavSyncSection
          config={{ ...baseConfig, username: "bob", password: "" }}
        />
      </QueryClientProvider>,
    );

    expect(
      (
        screen.getByPlaceholderText(
          "settings.webdavSync.passwordPlaceholder",
        ) as HTMLInputElement
      ).value,
    ).toBe("");
  });

  it("does not submit a preserved password again when testing without touching it", async () => {
    const view = renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledTimes(1);
    });

    view.rerender(
      <QueryClientProvider client={view.client}>
        <WebdavSyncSection config={{ ...baseConfig, password: "" }} />
      </QueryClientProvider>,
    );

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.test" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavTestConnection).toHaveBeenLastCalledWith(
        expect.objectContaining({
          password: "",
        }),
        true,
      );
    });
  });

  it("saves auto sync as true after toggle", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("switch", { name: "settings.webdavSync.autoSync" }),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "confirm.autoSync.confirm" }),
    );
    await waitFor(() => {
      expect(
        screen.getByRole("switch", { name: "settings.webdavSync.autoSync" }),
      ).toHaveAttribute("aria-checked", "true");
    });
    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.save" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncSaveSettings).toHaveBeenCalledWith(
        expect.objectContaining({
          autoSync: true,
        }),
        false,
      );
    });
  });

  it("blocks upload when there are unsaved changes", async () => {
    renderSection(baseConfig);

    fireEvent.change(
      screen.getByPlaceholderText("settings.webdavSync.usernamePlaceholder"),
      { target: { value: "bob" } },
    );
    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.upload" }),
    );

    expect(toastErrorMock).toHaveBeenCalledWith(
      "settings.webdavSync.unsavedChanges",
    );
    expect(settingsApiMock.webdavSyncFetchRemoteInfo).not.toHaveBeenCalled();
  });

  it("disables sync buttons until config is saved", () => {
    renderSection(undefined);

    const uploadButton = screen.getByRole("button", {
      name: "settings.webdavSync.upload",
    });
    const downloadButton = screen.getByRole("button", {
      name: "settings.webdavSync.download",
    });

    expect(uploadButton).toBeDisabled();
    expect(downloadButton).toBeDisabled();
    expect(settingsApiMock.webdavSyncFetchRemoteInfo).not.toHaveBeenCalled();
  });

  it("fetches remote info and uploads after confirmation", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.upload" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncFetchRemoteInfo).toHaveBeenCalledTimes(
        1,
      );
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.webdavSync.confirmUpload.confirm",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncUpload).toHaveBeenCalledTimes(1);
    });
    expect(toastSuccessMock).toHaveBeenCalledWith(
      "settings.webdavSync.uploadSuccess",
    );
  });

  it("blocks upload confirmation if form changes after dialog opens", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.upload" }),
    );
    await waitFor(() => {
      expect(settingsApiMock.webdavSyncFetchRemoteInfo).toHaveBeenCalledTimes(
        1,
      );
    });

    fireEvent.change(screen.getByPlaceholderText("cc-switch-sync"), {
      target: { value: "new-root" },
    });
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.webdavSync.confirmUpload.confirm",
      }),
    );

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        "settings.webdavSync.unsavedChanges",
      );
    });
    expect(settingsApiMock.webdavSyncUpload).not.toHaveBeenCalled();
  });

  it("fetches remote info and downloads after confirmation", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.download" }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncFetchRemoteInfo).toHaveBeenCalledTimes(
        1,
      );
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.webdavSync.confirmDownload.confirm",
      }),
    );

    await waitFor(() => {
      expect(settingsApiMock.webdavSyncDownload).toHaveBeenCalledTimes(1);
    });
    expect(toastSuccessMock).toHaveBeenCalledWith(
      "settings.webdavSync.downloadSuccess",
    );
  });

  it("blocks download confirmation if form changes after dialog opens", async () => {
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.download" }),
    );
    await waitFor(() => {
      expect(settingsApiMock.webdavSyncFetchRemoteInfo).toHaveBeenCalledTimes(
        1,
      );
    });

    fireEvent.change(screen.getByPlaceholderText("default"), {
      target: { value: "new-profile" },
    });
    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.webdavSync.confirmDownload.confirm",
      }),
    );

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        "settings.webdavSync.unsavedChanges",
      );
    });
    expect(settingsApiMock.webdavSyncDownload).not.toHaveBeenCalled();
  });

  it("shows info when no remote snapshot is found for download", async () => {
    settingsApiMock.webdavSyncFetchRemoteInfo.mockResolvedValueOnce({
      empty: true,
    });
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.download" }),
    );

    await waitFor(() => {
      expect(toastInfoMock).toHaveBeenCalledWith(
        "settings.webdavSync.noRemoteData",
      );
    });
    expect(settingsApiMock.webdavSyncDownload).not.toHaveBeenCalled();
  });

  it("blocks download when remote snapshot is incompatible", async () => {
    settingsApiMock.webdavSyncFetchRemoteInfo.mockResolvedValueOnce({
      deviceName: "Legacy Machine",
      createdAt: "2025-01-01T00:00:00Z",
      snapshotId: "legacy-snapshot",
      manifestRevision: "legacy:manifest-2",
      version: 1,
      compatible: false,
      artifacts: ["db.sql"],
    });
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.download" }),
    );

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        "settings.webdavSync.incompatibleVersion",
      );
    });
    expect(settingsApiMock.webdavSyncDownload).not.toHaveBeenCalled();
    expect(
      screen.queryByRole("button", {
        name: "settings.webdavSync.confirmDownload.confirm",
      }),
    ).not.toBeInTheDocument();
  });

  it("shows error when download fails after confirmation", async () => {
    settingsApiMock.webdavSyncDownload.mockRejectedValueOnce(new Error("boom"));
    renderSection(baseConfig);

    fireEvent.click(
      screen.getByRole("button", { name: "settings.webdavSync.download" }),
    );
    await waitFor(() => {
      expect(settingsApiMock.webdavSyncFetchRemoteInfo).toHaveBeenCalledTimes(
        1,
      );
    });

    fireEvent.click(
      screen.getByRole("button", {
        name: "settings.webdavSync.confirmDownload.confirm",
      }),
    );

    await waitFor(() => {
      expect(toastErrorMock).toHaveBeenCalledWith(
        "settings.webdavSync.downloadFailed",
      );
    });
  });
});
