import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { CodexHistoryRepairPanel } from "@/components/sessions/CodexHistoryRepairPanel";
import { proxyApi } from "@/lib/api/proxy";
import type {
  CodexHistorySessionListOutcome,
  CodexHistorySessionSummary,
} from "@/types/proxy";
import { toast } from "sonner";
import { confirm } from "@tauri-apps/plugin-dialog";

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: {
    unlockCodexModelPicker: vi.fn(),
    listCodexHistorySessions: vi.fn(),
    readCodexHistorySession: vi.fn(),
    repairCodexHistoryVisibility: vi.fn(),
  },
}));

vi.mock("sonner", () => ({
  toast: {
    success: vi.fn(),
    info: vi.fn(),
    error: vi.fn(),
  },
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  confirm: vi.fn(),
}));

// 构造最小历史列表返回值，用于验证前端参数而不依赖真实 SQLite。
function historyListFixture(
  overrides: Partial<CodexHistorySessionListOutcome> = {},
): CodexHistorySessionListOutcome {
  return {
    codexHome: "C:\\Users\\sunda\\.codex",
    stateDbPath: "C:\\Users\\sunda\\.codex\\state_5.sqlite",
    activeDbKind: "codex_root",
    liveConfigModelProvider: "openai",
    targetProviderCandidates: ["openai", "custom"],
    sourceCounts: [{ value: "vscode", count: 7 }],
    providerCounts: [
      { value: "openai", count: 4 },
      { value: "custom", count: 3 },
    ],
    totalMatched: 0,
    items: [],
    skippedReason: null,
    ...overrides,
  };
}

function historySessionFixture(id: string): CodexHistorySessionSummary {
  return {
    id,
    title: id,
    cwd: "C:\\work",
    model: "qwen3.8",
    modelProvider: "openai",
    source: "vscode",
    threadSource: "user",
    archived: false,
    hasUserEvent: true,
    updatedAtMs: Date.UTC(2026, 7, 30, 12, 34),
    updatedAt: null,
    rolloutPath: `C:\\sessions\\${id}.jsonl`,
  };
}

// 构造历史修复 dry-run/apply 返回值，覆盖确认流程需要展示的统计字段。
function repairOutcomeFixture(dryRun: boolean) {
  return {
    dryRun,
    codexHome: "C:\\Users\\sunda\\.codex",
    stateDbPath: "C:\\Users\\sunda\\.codex\\state_5.sqlite",
    activeDbKind: "codex_root",
    liveConfigModelProvider: "openai",
    targetProvider: "openai",
    sourceProviderIds: ["custom"],
    sqliteThreads: 7,
    rolloutThreadsDiscovered: 9,
    threadRowsToInsert: dryRun ? 2 : 0,
    threadRowsInserted: dryRun ? 0 : 2,
    prefixDuplicateRowsToRemove: 3,
    prefixDuplicateRowsRemoved: dryRun ? 0 : 3,
    internalTranscriptRowsToRemove: 2,
    internalTranscriptRowsRemoved: dryRun ? 0 : 2,
    threadMetadataRowsToRebuild: dryRun ? 5 : 0,
    threadMetadataRowsRebuilt: dryRun ? 0 : 5,
    backfillStateToUpdate: true,
    backfillStateUpdated: !dryRun,
    providerRowsToUpdate: dryRun ? 3 : 0,
    providerRowsUpdated: dryRun ? 0 : 3,
    rolloutFirstLinesToUpdate: 1,
    rolloutFirstLinesUpdated: dryRun ? 0 : 1,
    paginatedRolloutProviderUpdatesSkipped: 0,
    userEventRowsToUpdate: 0,
    userEventRowsUpdated: 0,
    visibleCandidateRows: 7,
    sessionIndexMissingToAppend: 2,
    sessionIndexAppended: dryRun ? 0 : 2,
    sessionIndexDuplicateRowsToRemove: 3,
    sessionIndexDuplicateRowsRemoved: dryRun ? 0 : 3,
    projectRows: 7,
    focusSelectedCount: 0,
    balancedRecentWindowEnabled: true,
    balancedRecentWindowRows: 7,
    balancedRecentWindowProjects: 2,
    maxPerProject: 10,
    maxTotal: 300,
    sourceFilter: "all",
    sqliteFocusRowsToUpdate: 0,
    sqliteFocusRowsUpdated: 0,
    sessionIndexTitlesToUpdate: 0,
    sessionIndexTitlesUpdated: 0,
    sessionIndexRowsToMove: 0,
    sessionIndexRowsMoved: 0,
    workspaceHintsToFix: 0,
    workspaceHintsFixed: 0,
    projectlessIdsToRemove: 0,
    projectlessIdsRemoved: 0,
    savedWorkspaceRootsToAdd: 0,
    savedWorkspaceRootsAdded: 0,
    rolloutMtimesToTouch: 1,
    rolloutMtimesTouched: dryRun ? 0 : 1,
    visibleProjectRowsInWindowBefore: 0,
    backupDir: dryRun ? null : "C:\\Users\\sunda\\.codex\\backups\\history",
    skippedReason: null,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(confirm).mockResolvedValue(true);
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {},
    configurable: true,
  });
  vi.mocked(proxyApi.listCodexHistorySessions).mockResolvedValue(
    historyListFixture(),
  );
  vi.mocked(proxyApi.readCodexHistorySession).mockResolvedValue({
    codexHome: "C:\\Users\\sunda\\.codex",
    stateDbPath: "C:\\Users\\sunda\\.codex\\state_5.sqlite",
    activeDbKind: "codex_root",
    session: null,
    messages: [],
    rolloutPath: null,
    skippedReason: null,
  });
  vi.mocked(proxyApi.repairCodexHistoryVisibility)
    .mockReset()
    .mockImplementation(async ({ dryRun }) => repairOutcomeFixture(dryRun));
});

describe("CodexHistoryRepairPanel", () => {
  it.each([
    [
      "codex_paginated_history_immutable: C:\\sessions\\rollout.jsonl: non-legacy history envelope; provider migration cannot safely rewrite byte-addressed history",
      true,
    ],
    ["打开 Codex active state DB 失败: access denied", false],
    ["Codex app-server request failed", false],
    ["读取 C:\\running\\codex.jsonl 失败", false],
    ["运行历史扫描失败: invalid JSON", false],
  ])(
    "does not turn a non-process repair failure into a quit-and-retry instruction: %s",
    async (error, immutable) => {
      vi.mocked(proxyApi.repairCodexHistoryVisibility)
        .mockReset()
        .mockRejectedValue(error);
      render(<CodexHistoryRepairPanel />);
      fireEvent.click(screen.getByRole("button", { name: "Confirm repair" }));
      await waitFor(() => expect(toast.error).toHaveBeenCalled());
      const message = vi.mocked(toast.error).mock.calls.at(-1)?.[0];
      expect(message).toContain(error);
      expect(message).not.toContain("then click again");
      if (immutable) {
        expect(message).toContain("cannot rewrite them");
        expect(message).toContain("Exiting or restarting Codex");
      } else {
        expect(message).toBe(error);
      }
      expect(confirm).not.toHaveBeenCalled();
      expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenCalledTimes(1);
      expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenCalledWith(
        expect.objectContaining({ dryRun: true }),
      );
    },
  );

  it("preserves the backend process guard instruction without duplicating it", async () => {
    const error =
      "Codex Desktop/app-server 仍在运行。请先完全退出 Codex 后再写入。检测到: ChatGPT.exe";
    vi.mocked(proxyApi.repairCodexHistoryVisibility)
      .mockReset()
      .mockRejectedValue(error);
    render(<CodexHistoryRepairPanel />);
    fireEvent.click(screen.getByRole("button", { name: "Confirm repair" }));
    await waitFor(() => expect(toast.error).toHaveBeenCalledWith(error));
  });

  it("renders the numeric epoch using the device timezone even when the ISO display field is missing", async () => {
    vi.mocked(proxyApi.listCodexHistorySessions).mockResolvedValue(
      historyListFixture({
        totalMatched: 1,
        items: [historySessionFixture("Timezone session")],
      }),
    );

    render(<CodexHistoryRepairPanel />);

    const row = await screen.findByRole("button", {
      name: /Timezone session/,
    });
    expect(row.textContent).toMatch(/\d{2}\/\d{2}.*\d{2}:\d{2}/);
    expect(row).toHaveTextContent("qwen3.8");
  });

  it("loads all projects by default even when opened from a selected session", async () => {
    render(
      <CodexHistoryRepairPanel
        initialProjectPath="C:\\Users\\sunda\\Documents\\ACPs 2\\ACPs Agent Adapter"
        showAutomationGuide
      />,
    );

    await waitFor(() => {
      expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledTimes(1);
    });

    expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledWith(
      expect.objectContaining({
        projectPath: null,
        sourceFilter: "all",
      }),
    );
    expect(
      screen.getByPlaceholderText(
        "Enter a project path when enabled; otherwise repair all projects",
      ),
    ).toHaveValue("");
    expect(
      screen.getByText(
        /No project limit; matching records across projects will be read and repaired/,
      ),
    ).toBeInTheDocument();
  });

  it("only passes projectPath after the single-project scope is enabled", async () => {
    render(
      <CodexHistoryRepairPanel initialProjectPath="C:\\Users\\sunda\\Documents\\ACPs 2" />,
    );

    await waitFor(() => {
      expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledTimes(1);
    });
    vi.mocked(proxyApi.listCodexHistorySessions).mockClear();

    fireEvent.click(
      screen.getByRole("checkbox", { name: "Repair one project only" }),
    );
    fireEvent.change(
      screen.getByPlaceholderText(
        "Enter a project path when enabled; otherwise repair all projects",
      ),
      { target: { value: "C:\\Users\\sunda\\Documents\\Project A" } },
    );
    fireEvent.click(screen.getByRole("button", { name: "Refresh records" }));

    await waitFor(() => {
      expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledWith(
        expect.objectContaining({
          projectPath: "C:\\Users\\sunda\\Documents\\Project A",
        }),
      );
    });
  });

  it("searches cached history and forces a scan only through Refresh records", async () => {
    render(<CodexHistoryRepairPanel />);
    const search = screen.getByRole("button", {
      name: "Search cached history",
    });
    const refresh = screen.getByRole("button", { name: "Refresh records" });
    await waitFor(() => expect(search).toBeEnabled());

    fireEvent.change(
      screen.getByRole("textbox", { name: "Search Codex history" }),
      {
        target: { value: "selected project" },
      },
    );
    fireEvent.click(search);

    expect(proxyApi.listCodexHistorySessions).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        query: "selected project",
        forceRolloutMetadataScan: false,
      }),
    );
    await waitFor(() => expect(refresh).toBeEnabled());
    fireEvent.click(refresh);
    expect(proxyApi.listCodexHistorySessions).toHaveBeenNthCalledWith(
      3,
      expect.objectContaining({
        query: "selected project",
        forceRolloutMetadataScan: true,
      }),
    );
    await waitFor(() => expect(refresh).toBeEnabled());
  });

  it.each(["retained", "replaced"])(
    "refreshes the %s detail and reports completion once after an applied repair",
    async (selection) => {
      const originalSession = historySessionFixture("Original session");
      const updatedSession =
        selection === "retained"
          ? originalSession
          : historySessionFixture("Replacement session");
      const initialList = historyListFixture({ items: [originalSession] });
      const repairedList = historyListFixture({ items: [updatedSession] });
      vi.mocked(proxyApi.listCodexHistorySessions)
        .mockResolvedValueOnce(initialList)
        .mockResolvedValueOnce(repairedList);
      const onRepairApplied = vi.fn();
      render(<CodexHistoryRepairPanel onRepairApplied={onRepairApplied} />);

      await waitFor(() =>
        expect(proxyApi.readCodexHistorySession).toHaveBeenCalledWith(
          expect.objectContaining({ sessionId: originalSession.id }),
        ),
      );
      fireEvent.click(screen.getByRole("button", { name: "Confirm repair" }));
      await waitFor(() => expect(toast.success).toHaveBeenCalledTimes(1));

      expect(onRepairApplied).toHaveBeenCalledTimes(1);
      expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledTimes(2);
      expect(proxyApi.listCodexHistorySessions).toHaveBeenLastCalledWith(
        expect.objectContaining({
          codexHome: repairedList.codexHome,
          stateDbPath: repairedList.stateDbPath,
          forceRolloutMetadataScan: false,
        }),
      );
      expect(proxyApi.readCodexHistorySession).toHaveBeenCalledTimes(2);
      expect(proxyApi.readCodexHistorySession).toHaveBeenLastCalledWith(
        expect.objectContaining({ sessionId: updatedSession.id }),
      );
      expect(toast.success).toHaveBeenCalledWith(
        "History repair written. Restart the Codex / ChatGPT app.",
        expect.any(Object),
      );
    },
  );

  it("keeps preview-only repairs from refreshing history or reporting completion", async () => {
    vi.mocked(confirm).mockResolvedValueOnce(false);
    const onRepairApplied = vi.fn();
    render(<CodexHistoryRepairPanel onRepairApplied={onRepairApplied} />);
    const repair = screen.getByRole("button", { name: "Confirm repair" });
    fireEvent.click(repair);
    await waitFor(() => expect(repair).toBeEnabled());

    expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenCalledTimes(1);
    expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenCalledWith(
      expect.objectContaining({ dryRun: true }),
    );
    expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledTimes(1);
    expect(onRepairApplied).not.toHaveBeenCalled();
    expect(toast.success).not.toHaveBeenCalled();
  });

  it("confirms with the close-Codex warning before applying the repair", async () => {
    render(<CodexHistoryRepairPanel />);

    await waitFor(() => {
      expect(proxyApi.listCodexHistorySessions).toHaveBeenCalledTimes(1);
    });
    fireEvent.click(screen.getByRole("button", { name: "Confirm repair" }));

    await waitFor(() => {
      expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenCalledTimes(2);
    });
    expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        dryRun: true,
        projectPath: null,
        targetProvider: null,
        sourceFilter: "all",
      }),
    );
    expect(confirm).toHaveBeenCalledWith(
      expect.stringContaining(
        "Before confirming repair, fully exit the Codex / ChatGPT app.",
      ),
      expect.objectContaining({ kind: "warning" }),
    );
    expect(confirm).toHaveBeenCalledWith(
      expect.stringContaining("thread_settings_applied"),
      expect.objectContaining({ kind: "warning" }),
    );
    expect(proxyApi.repairCodexHistoryVisibility).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        dryRun: false,
        projectPath: null,
        targetProvider: null,
      }),
    );
  });
});
