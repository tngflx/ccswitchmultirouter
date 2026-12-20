import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { CodexShutdownStatus } from "@/lib/api/codexShutdown";
import { proxyKeys } from "@/lib/query/proxy";
import type { Settings } from "@/types";
import type { AppProxyConfig, ProxyTakeoverStatus } from "@/types/proxy";
import { CodexShutdownPage } from "./CodexShutdownPage";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

vi.mock("react-i18next", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-i18next")>();
  return {
    ...actual,
    useTranslation: () => ({
      t: (key: string, values?: { count?: number }) =>
        values?.count === undefined ? key : `${key}:${values.count}`,
    }),
  };
});

const DISARMED: CodexShutdownStatus = {
  phase: "disarmed",
  dryRun: true,
  secondsRemaining: null,
  blockers: [],
  attempts: 0,
  error: null,
};

const RETRY_SETTINGS: Settings = {
  showInTray: true,
  minimizeToTrayOnClose: true,
  streamRetryMode: "safe",
  enableStreamRetry: true,
  streamRetryMaxAttempts: 2,
  streamRetryUnlimitedReconnects: false,
};

const PROXY_CONFIG: AppProxyConfig = {
  appType: "codex",
  enabled: true,
  autoFailoverEnabled: false,
  capacityRetryEnabled: false,
  maxRetries: 3,
  streamingFirstByteTimeout: 60,
  streamingIdleTimeout: 120,
  nonStreamingTimeout: 600,
  circuitFailureThreshold: 4,
  circuitSuccessThreshold: 2,
  circuitTimeoutSeconds: 60,
  circuitErrorRateThreshold: 0.6,
  circuitMinRequests: 10,
};

type ShutdownCommand =
  "get_codex_shutdown_status" | "arm_codex_shutdown" | "cancel_codex_shutdown";

const CODEX_TAKEOVER_OFF: ProxyTakeoverStatus = {
  claude: false,
  codex: false,
  gemini: false,
  grokbuild: false,
  opencode: false,
  openclaw: false,
  hermes: false,
};

function mockInvokeResponses(
  status:
    | CodexShutdownStatus
    | ((command: ShutdownCommand) => CodexShutdownStatus) = DISARMED,
  proxyConfig: AppProxyConfig | (() => Promise<AppProxyConfig>) = PROXY_CONFIG,
  takeoverStatus: ProxyTakeoverStatus = CODEX_TAKEOVER_OFF,
) {
  let currentProxyConfig = proxyConfig;
  vi.mocked(invoke).mockImplementation(async (command, args) => {
    switch (command) {
      case "get_codex_shutdown_status":
      case "arm_codex_shutdown":
      case "cancel_codex_shutdown":
        return typeof status === "function" ? status(command) : status;
      case "get_settings":
        return RETRY_SETTINGS;
      case "get_proxy_config_for_app":
        return typeof currentProxyConfig === "function"
          ? currentProxyConfig()
          : currentProxyConfig;
      case "get_proxy_takeover_status":
        return takeoverStatus;
      case "get_auto_failover_enabled":
        return typeof currentProxyConfig === "function"
          ? false
          : currentProxyConfig.autoFailoverEnabled;
      case "set_auto_failover_enabled":
        if (typeof currentProxyConfig !== "function") {
          currentProxyConfig = {
            ...currentProxyConfig,
            autoFailoverEnabled: (args as { enabled: boolean }).enabled,
          };
        }
        return null;
      case "patch_settings":
      case "set_codex_capacity_retry_enabled":
        return null;
      default:
        throw new Error(`Unexpected command ${command}`);
    }
  });
}

function mount(
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
) {
  return render(
    <QueryClientProvider client={client}>
      <CodexShutdownPage />
    </QueryClientProvider>,
  );
}

describe("CodexShutdownPage", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
  });

  it("starts a 60-second idle dry run by default and cancels it", async () => {
    let status = DISARMED;
    mockInvokeResponses((command) => {
      if (command === "arm_codex_shutdown") {
        status = {
          ...DISARMED,
          phase: "waiting",
          blockers: ["runningSessions"],
        };
      }
      if (command === "cancel_codex_shutdown") {
        status = { ...DISARMED, phase: "canceled" };
      }
      return status;
    });

    mount();
    expect(
      await screen.findByRole("checkbox", { name: "codexShutdown.dryRun" }),
    ).toBeChecked();
    fireEvent.click(
      screen.getByRole("button", { name: "codexShutdown.armPreview" }),
    );

    expect(
      await screen.findByText("codexShutdown.blockers.runningSessions"),
    ).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("arm_codex_shutdown", {
      dryRun: true,
      countdownSeconds: 60,
      mode: "idle",
    });

    const cancel = screen.getByRole("button", { name: "codexShutdown.cancel" });
    await waitFor(() => expect(cancel).toBeEnabled());
    fireEvent.click(cancel);
    expect(
      await screen.findByText("codexShutdown.phase.canceled"),
    ).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("cancel_codex_shutdown");
  });

  it("keeps the selected mode while disarmed and submits it", async () => {
    mockInvokeResponses({ ...DISARMED, mode: "idle" });
    const user = userEvent.setup();
    mount();
    await user.click(
      await screen.findByRole("combobox", { name: "codexShutdown.mode" }),
    );
    await user.click(
      await screen.findByRole("option", { name: "codexShutdown.recoveryMode" }),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "codexShutdown.armPreview" }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("arm_codex_shutdown", {
        dryRun: true,
        countdownSeconds: 60,
        mode: "recovery",
      }),
    );
  });

  it.each(["idle", "recovery"] as const)(
    "restores the current %s run after remount and cancel",
    async (mode) => {
      let status: CodexShutdownStatus = { ...DISARMED, mode, phase: "waiting" };
      mockInvokeResponses((command) => {
        if (command === "cancel_codex_shutdown")
          status = { ...status, phase: "canceled" };
        return status;
      });
      const firstMount = mount();
      expect(
        await screen.findByText(
          mode === "idle"
            ? "codexShutdown.idleRequirements"
            : "codexShutdown.freshFailuresRequired",
        ),
      ).toBeVisible();
      firstMount.unmount();
      mount();
      expect(
        await screen.findByText(
          mode === "idle"
            ? "codexShutdown.idleRequirements"
            : "codexShutdown.freshFailuresRequired",
        ),
      ).toBeVisible();
      fireEvent.click(
        await screen.findByRole("button", { name: "codexShutdown.cancel" }),
      );
      const selection = await screen.findByRole("combobox", {
        name: "codexShutdown.mode",
      });
      expect(selection).toHaveTextContent(
        mode === "idle"
          ? "codexShutdown.idleMode"
          : "codexShutdown.recoveryMode",
      );
    },
  );

  it("polls an accepted shutdown until abandonment and allows rearming", async () => {
    let reads = 0;
    mockInvokeResponses((command) => {
      if (command === "arm_codex_shutdown")
        return { ...DISARMED, mode: "idle", phase: "waiting" };
      reads += 1;
      return {
        ...DISARMED,
        mode: "idle",
        dryRun: false,
        phase: reads < 3 ? "shutdownRequested" : "canceled",
        blockers: reads < 3 ? [] : ["shutdownAbandoned"],
      };
    });
    mount();
    expect(
      await screen.findByText("codexShutdown.phase.shutdownRequested"),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "codexShutdown.cancel" }),
    ).toBeNull();
    expect(
      await screen.findByText(
        "codexShutdown.blockers.shutdownAbandoned",
        {},
        { timeout: 4000 },
      ),
    ).toBeVisible();
    const readsAtCancellation = reads;
    fireEvent.click(
      screen.getByRole("button", { name: "codexShutdown.armPreview" }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("arm_codex_shutdown", {
        dryRun: true,
        countdownSeconds: 60,
        mode: "idle",
      }),
    );
    expect(readsAtCancellation).toBeGreaterThanOrEqual(3);
  });

  it("polls the active countdown and renders the completed dry run", async () => {
    let statusReads = 0;
    mockInvokeResponses(() => {
      statusReads += 1;
      if (statusReads >= 3) return { ...DISARMED, phase: "previewComplete" };
      return {
        ...DISARMED,
        phase: "countdown",
        secondsRemaining: 3 - statusReads,
      };
    });

    mount();
    expect(await screen.findByText("codexShutdown.remaining:2")).toBeVisible();
    expect(
      await screen.findByText(
        "codexShutdown.previewResult",
        {},
        { timeout: 3000 },
      ),
    ).toBeVisible();
    await waitFor(() => expect(statusReads).toBeGreaterThanOrEqual(3));
    expect(invoke).toHaveBeenCalledWith("get_codex_shutdown_status");

    fireEvent.click(
      screen.getByRole("button", { name: /codexShutdown.retrySettings/ }),
    );
    expect(
      await screen.findByRole("switch", { name: "proxy.capacityRetry.label" }),
    ).toBeVisible();
    expect(screen.queryByText("codexShutdown.retryLoadError")).toBeNull();
  });

  it("arms live shutdown with the selected duration after confirmation", async () => {
    mockInvokeResponses((command) =>
      command === "arm_codex_shutdown"
        ? {
            ...DISARMED,
            phase: "waiting",
            dryRun: false,
            blockers: ["checking"],
          }
        : DISARMED,
    );
    const user = userEvent.setup();

    mount();
    await user.click(
      await screen.findByRole("combobox", { name: "codexShutdown.duration" }),
    );
    await user.click(
      await screen.findByRole("option", { name: "codexShutdown.seconds:120" }),
    );
    fireEvent.click(
      await screen.findByRole("checkbox", { name: "codexShutdown.dryRun" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "codexShutdown.arm" }));
    const dialog = screen.getByRole("dialog", {
      name: "codexShutdown.confirmTitle",
    });
    expect(invoke).not.toHaveBeenCalledWith(
      "arm_codex_shutdown",
      expect.anything(),
    );

    fireEvent.click(
      within(dialog).getByRole("button", { name: "codexShutdown.arm" }),
    );
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("arm_codex_shutdown", {
        dryRun: false,
        countdownSeconds: 120,
        mode: "idle",
      });
    });
  });

  it("keeps controls hidden while Windows shutdown is being requested", async () => {
    mockInvokeResponses({
      ...DISARMED,
      phase: "requesting",
      dryRun: false,
    });

    mount();

    expect(
      await screen.findByText("codexShutdown.phase.requesting"),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "codexShutdown.cancel" }),
    ).toBeNull();
    expect(
      screen.queryByRole("button", { name: "codexShutdown.arm" }),
    ).toBeNull();
  });

  it("shows recovery counters for a completed recovery dry run", async () => {
    mockInvokeResponses({
      ...DISARMED,
      phase: "previewComplete",
      mode: "recovery",
      exhaustedTurns: 2,
      attempts: 6,
      desktopSessions: 1,
      proxyInFlight: 0,
    });

    mount();

    expect(
      await screen.findByText("codexShutdown.readinessTitle"),
    ).toBeVisible();
    expect(screen.getByText("codexShutdown.exhaustedTurns")).toBeVisible();
    expect(screen.getByText("codexShutdown.retryAttempts")).toBeVisible();
    expect(screen.getByText("codexShutdown.desktopSessions")).toBeVisible();
    expect(screen.getByText("codexShutdown.proxyInFlight")).toBeVisible();
    expect(screen.getByText("codexShutdown.readyRetries")).toBeVisible();
  });

  it("shows idle readiness with observed sessions and proxy work", async () => {
    mockInvokeResponses({
      ...DISARMED,
      mode: "idle",
      phase: "previewComplete",
      desktopSessions: 3,
      proxyInFlight: 0,
    });
    mount();
    expect(
      await screen.findByText("codexShutdown.readinessTitle"),
    ).toBeVisible();
    expect(screen.getByText("codexShutdown.desktopSessions")).toBeVisible();
    expect(screen.getByText("codexShutdown.proxyInFlight")).toBeVisible();
    expect(screen.getByText("codexShutdown.readyProxy")).toBeVisible();
    expect(screen.queryByText("codexShutdown.exhaustedTurns")).toBeNull();
    expect(screen.queryByText("codexShutdown.retryAttempts")).toBeNull();
    expect(screen.queryByText("codexShutdown.readyRetries")).toBeNull();
  });

  it("shows blocker reasons without readiness numbers while checks are blocked", async () => {
    mockInvokeResponses({
      ...DISARMED,
      phase: "waiting",
      blockers: ["runningSessions"],
      exhaustedTurns: 2,
      attempts: 6,
      desktopSessions: 1,
      proxyInFlight: 0,
    });

    mount();

    expect(
      await screen.findByText("codexShutdown.blockers.runningSessions"),
    ).toBeVisible();
    expect(screen.queryByText("codexShutdown.readinessTitle")).toBeNull();
  });

  it("routes retry setting changes to their dedicated backend commands", async () => {
    mockInvokeResponses(
      DISARMED,
      { ...PROXY_CONFIG, autoFailoverEnabled: false },
      { ...CODEX_TAKEOVER_OFF, codex: true },
    );
    const user = userEvent.setup();
    mount();

    await user.click(
      await screen.findByRole("button", {
        name: /codexShutdown.retrySettings/,
      }),
    );
    await user.click(
      screen.getByRole("radio", {
        name: "settings.advanced.proxy.streamRetryAggressive",
      }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("patch_settings", {
        patch: { streamRetryMode: "aggressive", enableStreamRetry: true },
      }),
    );

    const capacity = screen.getByRole("switch", {
      name: "proxy.capacityRetry.label",
    });
    await user.click(capacity);
    expect(invoke).toHaveBeenCalledWith("set_codex_capacity_retry_enabled", {
      enabled: true,
    });

    const failover = screen.getByRole("switch", {
      name: "codexShutdown.autoFailover",
    });
    await user.click(failover);
    expect(invoke).toHaveBeenCalledWith("set_auto_failover_enabled", {
      appType: "codex",
      enabled: true,
    });
  });

  it("blocks enabling failover when Codex takeover is off", async () => {
    mockInvokeResponses();
    const user = userEvent.setup();
    mount();

    await user.click(
      await screen.findByRole("button", {
        name: /codexShutdown.retrySettings/,
      }),
    );
    const failover = await screen.findByRole("switch", {
      name: "codexShutdown.autoFailover",
    });

    expect(failover).not.toBeChecked();
    expect(failover).toBeDisabled();
    await user.click(failover);
    expect(invoke).not.toHaveBeenCalledWith("set_auto_failover_enabled", {
      appType: "codex",
      enabled: true,
    });
  });

  it("waits for the proxy configuration before showing the failover state", async () => {
    let finishRead!: (config: AppProxyConfig) => void;
    const configRead = new Promise<AppProxyConfig>((resolve) => {
      finishRead = resolve;
    });
    mockInvokeResponses(DISARMED, () => configRead, {
      ...CODEX_TAKEOVER_OFF,
      codex: true,
    });
    const user = userEvent.setup();
    mount();

    await user.click(
      await screen.findByRole("button", {
        name: /codexShutdown.retrySettings/,
      }),
    );
    expect(screen.getByText("common.loading")).toBeVisible();
    expect(
      screen.queryByRole("switch", { name: "codexShutdown.autoFailover" }),
    ).toBeNull();

    finishRead({ ...PROXY_CONFIG, autoFailoverEnabled: true });
    expect(
      await screen.findByRole("switch", { name: "codexShutdown.autoFailover" }),
    ).toBeChecked();
    expect(invoke).not.toHaveBeenCalledWith("get_auto_failover_enabled", {
      appType: "codex",
    });
  });

  it("disables cached failover controls when reading proxy configuration fails", async () => {
    mockInvokeResponses(DISARMED, () =>
      Promise.reject(new Error("read failed")),
    );
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    client.setQueryData(proxyKeys.appConfig("codex"), {
      ...PROXY_CONFIG,
      autoFailoverEnabled: true,
    });
    const user = userEvent.setup();
    mount(client);

    await user.click(
      await screen.findByRole("button", {
        name: /codexShutdown.retrySettings/,
      }),
    );
    expect(
      await screen.findByText("codexShutdown.retryLoadError"),
    ).toBeVisible();
    const failover = screen.getByRole("switch", {
      name: "codexShutdown.autoFailover",
    });
    expect(failover).toBeChecked();
    expect(failover).toBeDisabled();
    await user.click(failover);
    expect(invoke).not.toHaveBeenCalledWith("set_auto_failover_enabled", {
      appType: "codex",
      enabled: false,
    });
  });

  it("allows disabling recorded failover while Codex takeover is off", async () => {
    mockInvokeResponses(
      DISARMED,
      { ...PROXY_CONFIG, autoFailoverEnabled: true },
      CODEX_TAKEOVER_OFF,
    );
    const user = userEvent.setup();
    mount();

    await user.click(
      await screen.findByRole("button", {
        name: /codexShutdown.retrySettings/,
      }),
    );
    const failover = await screen.findByRole("switch", {
      name: "codexShutdown.autoFailover",
    });

    expect(failover).toBeChecked();
    expect(failover).not.toBeDisabled();
    await user.click(failover);
    expect(invoke).toHaveBeenCalledWith("set_auto_failover_enabled", {
      appType: "codex",
      enabled: false,
    });
    await waitFor(() => expect(failover).not.toBeChecked());
  });
});
