import type { ComponentProps, ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { CodexAgentActivityStatus } from "@/lib/api/codexAgentActivity";
import { useRequestHealthOverview } from "@/hooks/useRequestHealthDiagnostics";
import type { CodexAgentActivityQuery } from "./CodexAgentActivityCards";
import { CockpitDashboardPage } from "./CockpitDashboardPage";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock("@/hooks/useRequestHealthDiagnostics", () => ({
  useRequestHealthDiagnostics: () => ({
    snapshot: undefined,
    isRefreshing: false,
    error: null,
    refresh: vi.fn(),
  }),
  useRequestHealthOverview: vi.fn(() => ({
    data: undefined,
    isRefreshing: false,
    failed: false,
    refresh: vi.fn(),
  })),
}));

vi.mock("@/components/codex/StreamRetryActivityPanel", () => ({
  StreamRetryActivityPanel: () => <div data-testid="retry-activity-panel" />,
}));

vi.mock("./CodexCompatibilityCard", () => ({
  CodexCompatibilityCard: () => <h4>Codex compatibility</h4>,
}));

vi.mock("./CodexStorageHygieneCard", () => ({
  CodexStorageHygieneCard: ({
    activity,
  }: {
    activity: CodexAgentActivityQuery;
  }) => <div data-testid="cleanup-count">{activity.data?.scratch.removed}</div>,
}));

vi.mock("@/components/settings/RequestHealthPanel", () => ({
  RequestHealthPanel: ({
    retryActivity,
    codexCompatibility,
    codexStorageHygiene,
    codexAgentActivity,
    codexGuidelineSignals,
    onRefresh,
  }: {
    retryActivity?: ReactNode;
    codexCompatibility?: ReactNode;
    codexStorageHygiene?: ReactNode;
    codexAgentActivity?: ComponentProps<
      typeof import("@/components/settings/RequestHealthPanel").RequestHealthPanel
    >["codexAgentActivity"];
    codexGuidelineSignals?: ReactNode;
    onRefresh: () => void;
  }) => (
    <div>
      <button type="button" onClick={onRefresh}>
        Refresh Cockpit
      </button>
      {codexCompatibility}
      {codexStorageHygiene}
      {typeof codexAgentActivity === "function"
        ? codexAgentActivity(undefined, null)
        : codexAgentActivity}
      {codexGuidelineSignals}
      {retryActivity}
    </div>
  ),
}));

const activity: CodexAgentActivityStatus = {
  enabled: true,
  hooksConfigured: true,
  windowHours: 24,
  lastHookAt: null,
  agentsStarted: 0,
  agentsWithStop: 0,
  spawnCalls: 0,
  historyForkRequests: 0,
  appBuildRequests: 0,
  sharedCleanupRequests: 0,
  recentAgents: [],
  recentFlags: [],
  scratch: {
    started: 0,
    removed: 0,
    alreadyAbsent: 0,
    failed: 0,
    unconfirmed: 0,
    previousRemoved: 0,
  },
  scratchCommand: null,
};

function mount() {
  const client = new QueryClient();
  return render(<CockpitDashboardPage />, {
    wrapper: ({ children }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    ),
  });
}

describe("CockpitDashboardPage", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockResolvedValue(activity);
  });

  it("includes Codex compatibility without waiting for request metrics", () => {
    mount();
    expect(
      screen.getByRole("heading", { name: "Codex compatibility" }),
    ).toBeVisible();
  });

  it("shows retry activity inline without requiring a toggle", async () => {
    const view = mount();

    expect(screen.getByTestId("retry-activity-panel")).toBeVisible();

    view.rerender(<CockpitDashboardPage initialSection="retryActivity" />);

    await waitFor(() => {
      expect(screen.getByTestId("retry-activity-panel")).toBeVisible();
    });
  });

  it("shares initial and manual activity reads across all three cards", async () => {
    const at = 1_800_000_000;
    vi.mocked(invoke)
      .mockResolvedValueOnce(activity)
      .mockResolvedValueOnce({
        ...activity,
        lastHookAt: at,
        agentsStarted: 1,
        spawnCalls: 1,
        appBuildRequests: 1,
        recentAgents: [
          { id: "agent-test", role: "worker", startedAt: at, stoppedAt: null },
        ],
        recentFlags: [{ session: "session-test", at, kind: "appBuild" }],
        scratch: { ...activity.scratch, started: 3, removed: 3 },
      });
    mount();
    expect(
      screen.getAllByText("cockpitDashboard.agentActivity.loading"),
    ).toHaveLength(2);
    expect(
      await screen.findByText("cockpitDashboard.agentActivity.noEvidence"),
    ).toBeVisible();
    expect(
      screen.getByText("cockpitDashboard.guidelineSignals.toolUnobserved"),
    ).toBeVisible();
    expect(
      screen.queryByText("cockpitDashboard.agentActivity.started"),
    ).toBeNull();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(useRequestHealthOverview).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Refresh Cockpit" }));
    expect(await screen.findByText("agent-test")).toBeVisible();
    const lifecycle = within(
      screen.getByRole("region", {
        name: "cockpitDashboard.agentActivity.title",
      }),
    );
    expect(
      lifecycle.getByText("cockpitDashboard.agentActivity.stopMissing"),
    ).toBeVisible();
    expect(lifecycle.getByText("0")).toBeVisible();
    const signals = within(
      screen.getByRole("region", {
        name: "cockpitDashboard.guidelineSignals.title",
      }),
    );
    expect(signals.getByText("session-test")).toBeVisible();
    expect(
      signals.getAllByText("cockpitDashboard.guidelineSignals.appBuild"),
    ).toHaveLength(2);
    expect(screen.getByTestId("cleanup-count")).toHaveTextContent("3");
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(invoke).toHaveBeenLastCalledWith("get_codex_agent_activity");
  });

  it("opts in with the persisted response and gives client trust instructions", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({
      ...activity,
      enabled: false,
      hooksConfigured: false,
    });
    mount();
    expect(
      await screen.findAllByText("cockpitDashboard.agentActivity.disabled"),
    ).toHaveLength(2);
    const toggle = screen.getByRole("switch", {
      name: "cockpitDashboard.agentActivity.toggle",
    });
    expect(toggle).not.toBeChecked();
    fireEvent.click(toggle);

    expect(
      await screen.findByText("cockpitDashboard.agentActivity.trust"),
    ).toBeVisible();
    expect(toggle).toBeChecked();
    expect(invoke).toHaveBeenLastCalledWith(
      "set_codex_agent_activity_enabled",
      { enabled: true },
    );
  });

  it("reports hook configuration and read failures without measured counts", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce({ ...activity, hooksConfigured: false })
      .mockRejectedValueOnce(new Error("Activity unavailable"));
    mount();
    expect(
      await screen.findAllByText(
        "cockpitDashboard.agentActivity.notConfigured",
      ),
    ).toHaveLength(2);
    fireEvent.click(screen.getByRole("button", { name: "Refresh Cockpit" }));
    expect(
      await screen.findAllByText("cockpitDashboard.agentActivity.unavailable"),
    ).toHaveLength(2);
    expect(
      screen.queryByText("cockpitDashboard.agentActivity.started"),
    ).toBeNull();
    expect(
      screen.queryByText("cockpitDashboard.guidelineSignals.spawnCalls"),
    ).toBeNull();
  });
});
