import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { CodexStorageHygieneStatus } from "@/lib/api/codexStorageHygiene";
import type { CodexAgentActivityQuery } from "./CodexAgentActivityCards";
import { CodexStorageHygieneCard } from "./CodexStorageHygieneCard";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: Record<string, unknown>) =>
      values ? `${key}:${Object.values(values).join(":")}` : key,
  }),
}));

const status: CodexStorageHygieneStatus = {
  enabled: false,
  sessionsBytes: 2 * 1024 ** 3,
  archivedBytes: 3 * 1024 ** 3,
  databasesBytes: 1024 ** 3,
  visualizationsBytes: 1024 ** 3,
  cachesBytes: 1024 ** 3,
  totalBytes: 8 * 1024 ** 3,
  baselineBytes: 9 * 1024 ** 3,
  savedBytes: 2 * 1024 ** 3,
  growthBytes: 0,
  agentThreads: 4,
  policyApplied: false,
  available: true,
};

const activity: CodexAgentActivityQuery = {
  data: {
    enabled: false,
    hooksConfigured: false,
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
      started: 19,
      removed: 6,
      alreadyAbsent: 2,
      failed: 3,
      unconfirmed: 8,
      previousRemoved: 5,
      currentRemovedBytes: 3 * 1024 ** 2,
      previousRemovedBytes: 1024 ** 2,
      retainedRemoved: 42,
      retainedRemovedBytes: 5 * 1024 ** 2,
    },
    scratchCommand: "node managed-scratch.mjs -- your-command",
  },
  isError: false,
  isPending: false,
  isFetching: false,
};

function mount(result = activity) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <CodexStorageHygieneCard activity={result} onRefreshCleanup={vi.fn()} />
    </QueryClientProvider>,
  );
}

describe("CodexStorageHygieneCard", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockResolvedValue(status);
  });

  it("shows reclaimed bytes and the effective thread cap", async () => {
    mount();
    expect((await screen.findAllByText("2.00 GB")).length).toBeGreaterThan(0);
    expect(screen.getByText("8.00 GB")).toBeTruthy();
    expect(
      screen.getByText(
        (_, element) =>
          element?.tagName === "P" &&
          (element.textContent ?? "").includes(
            "cockpitDashboard.storageHygiene.threads:4",
          ),
      ),
    ).toBeTruthy();
    expect(invoke).toHaveBeenCalledWith("get_codex_storage_hygiene_status");
  });

  it("shows the toggle on when the config policy is active", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({
      ...status,
      enabled: false,
      policyApplied: true,
    });
    mount();
    const toggle = await screen.findByRole("switch", {
      name: "cockpitDashboard.storageHygiene.toggle",
    });
    await waitFor(() => expect(toggle).toBeChecked());
  });

  it("persists the toggle through the dedicated command", async () => {
    vi.mocked(invoke)
      .mockResolvedValueOnce(status)
      .mockResolvedValueOnce({
        ...status,
        enabled: true,
        savedBytes: 0,
      });
    mount();
    await screen.findAllByText("8.00 GB");
    const toggle = await screen.findByRole("switch", {
      name: "cockpitDashboard.storageHygiene.toggle",
    });
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("set_codex_storage_hygiene_enabled", {
        enabled: true,
      }),
    );
  });

  it("shows cleanup receipts alongside size deltas even with activity hooks off", async () => {
    mount();
    expect((await screen.findAllByText("2.00 GB")).length).toBeGreaterThan(0);
    const expected = {
      cleanupStarted: "19",
      cleanupRemoved: "6",
      cleanupAlreadyAbsent: "2",
      cleanupFailed: "3",
      cleanupUnconfirmed: "8",
      "previousRemoved:24": "5",
      cleanupBytes: "3.0 MB",
      "previousCleanupBytes:24": "1.0 MB",
    };
    for (const [label, value] of Object.entries(expected)) {
      expect(
        screen.getByText(`cockpitDashboard.storageHygiene.${label}`)
          .nextElementSibling,
      ).toHaveTextContent(value);
    }
    expect(
      screen.getByText(
        "cockpitDashboard.storageHygiene.retainedCleanup:42:5.0 MB",
      ),
    ).toBeVisible();

    fireEvent.click(
      screen.getByRole("button", {
        name: "cockpitDashboard.storageHygiene.copyCommand",
      }),
    );
    expect(
      await screen.findByText("cockpitDashboard.storageHygiene.commandCopied"),
    ).toBeVisible();
    expect(invoke).toHaveBeenCalledWith("copy_text_to_clipboard", {
      text: activity.data?.scratchCommand,
    });
  });

  it("marks unobserved and unavailable cleanup independently of storage size", async () => {
    const data = activity.data!;
    const view = mount({
      ...activity,
      data: {
        ...data,
        scratch: {
          started: 0,
          removed: 0,
          alreadyAbsent: 0,
          failed: 0,
          unconfirmed: 0,
          previousRemoved: 5,
        },
      },
    });
    expect(
      screen.getByText("cockpitDashboard.storageHygiene.cleanupNoEvidence:24"),
    ).toBeVisible();
    expect(
      screen.queryByText("cockpitDashboard.storageHygiene.cleanupRemoved"),
    ).toBeNull();
    expect(
      screen.getByText("cockpitDashboard.storageHygiene.previousRemoved:24"),
    ).toBeVisible();
    view.unmount();

    mount({ ...activity, isError: true });
    expect(
      screen.getByText("cockpitDashboard.storageHygiene.cleanupUnavailable"),
    ).toBeVisible();
    expect(await screen.findByText("8.00 GB")).toBeVisible();
  });
});
