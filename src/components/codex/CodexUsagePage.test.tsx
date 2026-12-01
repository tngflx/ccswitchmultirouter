import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { CodexUsagePage } from "./CodexUsagePage";
import { useSubscriptionQuota } from "@/lib/query/subscription";
import {
  useModelStats,
  useQuotaCollaborationOverview,
  useSyncQuotaCollaboration,
  useUsageSummary,
} from "@/lib/query/usage";
import { useSettingsQuery } from "@/lib/query";
import { settingsApi } from "@/lib/api";

const invalidateQueries = vi.fn();
const cancelQueries = vi.fn();

vi.mock("@tanstack/react-query", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tanstack/react-query")>()),
  useQueryClient: () => ({ invalidateQueries, cancelQueries }),
}));

vi.mock("@/lib/query", () => ({
  useSettingsQuery: vi.fn(),
}));

vi.mock("@/lib/api", () => ({
  settingsApi: {
    patch: vi.fn(),
    openExternal: vi.fn(),
  },
}));

vi.mock("@/lib/query/subscription", () => ({
  useSubscriptionQuota: vi.fn(),
}));

vi.mock("@/lib/query/usage", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/query/usage")>()),
  useUsageSummary: vi.fn(),
  useModelStats: vi.fn(),
  useQuotaCollaborationOverview: vi.fn(),
  useSyncQuotaCollaboration: vi.fn(),
}));

const mockedUseSubscriptionQuota = vi.mocked(useSubscriptionQuota);
const mockedUseUsageSummary = vi.mocked(useUsageSummary);
const mockedUseModelStats = vi.mocked(useModelStats);
const mockedUseQuotaCollaborationOverview = vi.mocked(
  useQuotaCollaborationOverview,
);
const mockedUseSyncQuotaCollaboration = vi.mocked(useSyncQuotaCollaboration);
const mockedUseSettingsQuery = vi.mocked(useSettingsQuery);
const mockedSettingsApi = vi.mocked(settingsApi);

/** 生成测试用的 quota query 返回值，避免每条用例重复声明 React Query 字段。 */
function mockQuotaResult(data: unknown, isFetching = false, refetch = vi.fn()) {
  mockedUseSubscriptionQuota.mockReturnValue({
    data,
    isFetching,
    refetch,
  } as any);
}

/** 提供空的多设备协作数据，保证额度页测试只聚焦声明的场景。 */
function mockEmptyQuotaCollaboration(
  configured = false,
  mutateAsync = vi.fn().mockResolvedValue(undefined),
) {
  mockedUseQuotaCollaborationOverview.mockReturnValue({
    data: {
      configured,
      mode: "observe",
      enforceRemainingPercent: 20,
      deviceId: "test-device",
      reports: [],
      latestWindowUtilization: {},
      latestWindowCapturedAt: null,
      warning: null,
    },
    isFetching: false,
    refetch: vi.fn(),
  } as any);
  mockedUseSyncQuotaCollaboration.mockReturnValue({
    mutateAsync,
    isPending: false,
  } as any);
}

/** 提供可保存的最小设置，覆盖协作配置的读写路径。 */
function mockSettings() {
  mockedUseSettingsQuery.mockReturnValue({
    data: {
      quotaCollaboration: {
        deviceId: "test-device",
        deviceName: "测试设备",
        mode: "observe",
        enforceRemainingPercent: 20,
        latestWindowUtilization: {},
        latestWindowCapturedAt: null,
      },
    },
  } as any);
}

/** 提供空的本地统计 query，保证额度页测试只聚焦声明的场景。 */
function mockEmptyLocalUsage() {
  mockedUseUsageSummary.mockReturnValue({
    data: {
      totalRequests: 0,
      totalCost: "0",
      totalInputTokens: 0,
      totalOutputTokens: 0,
      totalCacheCreationTokens: 0,
      totalCacheReadTokens: 0,
      successRate: 0,
      realTotalTokens: 0,
      cacheHitRate: 0,
    },
    isFetching: false,
    refetch: vi.fn(),
  } as any);
  mockedUseModelStats.mockReturnValue({
    data: [],
    refetch: vi.fn(),
  } as any);
}

describe("CodexUsagePage", () => {
  beforeEach(() => {
    mockedUseSubscriptionQuota.mockReset();
    mockedUseUsageSummary.mockReset();
    mockedUseModelStats.mockReset();
    mockedUseQuotaCollaborationOverview.mockReset();
    mockedUseSyncQuotaCollaboration.mockReset();
    mockedUseSettingsQuery.mockReset();
    mockedSettingsApi.patch.mockReset();
    mockedSettingsApi.openExternal.mockReset();
    invalidateQueries.mockReset();
    cancelQueries.mockReset();
    mockEmptyLocalUsage();
    mockEmptyQuotaCollaboration();
    mockSettings();
  });

  it("renders Codex usage windows and banked reset credits", () => {
    mockQuotaResult({
      tool: "codex",
      credentialStatus: "valid",
      credentialMessage: null,
      success: true,
      tiers: [
        {
          name: "five_hour",
          utilization: 36,
          resetsAt: "2026-07-06T15:00:00.000Z",
        },
        {
          name: "seven_day",
          utilization: 68,
          resetsAt: "2026-07-12T15:00:00.000Z",
        },
      ],
      extraUsage: null,
      resetCredits: {
        availableCount: 2,
        credits: [
          {
            resetType: "rate_limit",
            status: "available",
            expiresAt: "2026-07-08T15:00:00.000Z",
            title: "Banked reset",
          },
        ],
      },
      resetCreditsError: "one credit missing expiry",
      error: null,
      queriedAt: 1783300000000,
    });

    render(<CodexUsagePage />);

    expect(
      screen.getByText("Codex usage and reset credits"),
    ).toBeInTheDocument();
    expect(screen.getByText("Quick guide")).toBeInTheDocument();
    expect(screen.getByText("Open from the Codex toolbar")).toBeInTheDocument();
    expect(
      screen.getByText("Decide using windows and expiry"),
    ).toBeInTheDocument();
    expect(screen.getByText("5-hour window")).toBeInTheDocument();
    expect(screen.getByText("Weekly window")).toBeInTheDocument();
    expect(screen.getByText("Stored reset credits")).toBeInTheDocument();
    expect(screen.getByText("2 available")).toBeInTheDocument();
    expect(screen.getByText("Banked reset")).toBeInTheDocument();
    expect(
      screen.getByText(/Reset credit details are incomplete/),
    ).toBeInTheDocument();
    expect(screen.getByText("Local usage pace")).toBeInTheDocument();
    expect(
      screen.getByText(/No local Codex usage records are available/),
    ).toBeInTheDocument();
  });

  it("uses the header refresh to recover from quota problems and reloads reports after quota", async () => {
    const user = userEvent.setup();
    let completeQuotaRefresh!: () => void;
    const quotaRefresh = new Promise<void>((resolve) => {
      completeQuotaRefresh = resolve;
    });
    const refetchQuota = vi.fn(() => quotaRefresh);
    mockQuotaResult(
      {
        tool: "codex",
        credentialStatus: "not_found",
        credentialMessage: "未找到 Codex 登录文件",
        success: false,
        tiers: [],
        extraUsage: null,
        resetCredits: null,
        resetCreditsError: null,
        error: null,
        queriedAt: null,
      },
      false,
      refetchQuota,
    );
    const refetchTodayUsage = vi.fn().mockRejectedValue(new Error("DB busy"));
    const refetchModels = vi.fn();
    const refetchCollaboration = vi.fn();
    mockedUseUsageSummary.mockReturnValue({
      refetch: refetchTodayUsage,
    } as any);
    mockedUseModelStats.mockReturnValue({ refetch: refetchModels } as any);
    mockedUseQuotaCollaborationOverview.mockReturnValue({
      refetch: refetchCollaboration,
    } as any);

    render(<CodexUsagePage />);

    expect(screen.getByText("Codex login unavailable")).toBeInTheDocument();
    expect(screen.getByText("未找到 Codex 登录文件")).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: /^refresh/i })).toHaveLength(
      1,
    );

    const refresh = screen.getByRole("button", { name: /^refresh$/i });
    await user.click(refresh);
    expect(refresh).toBeDisabled();
    expect(refetchQuota).toHaveBeenCalledTimes(1);
    expect(refetchTodayUsage).toHaveBeenCalledTimes(1);
    expect(refetchModels).toHaveBeenCalledTimes(1);
    expect(refetchCollaboration).not.toHaveBeenCalled();

    completeQuotaRefresh();
    await waitFor(() => expect(refresh).toBeEnabled());
    expect(cancelQueries).toHaveBeenCalledWith({
      queryKey: ["usage", "quota-collaboration"],
      exact: true,
    });
    expect(refetchCollaboration).toHaveBeenCalledTimes(1);
  });

  it("renders token pace and model distribution without treating it as official quota", () => {
    mockQuotaResult({
      tool: "codex",
      credentialStatus: "valid",
      credentialMessage: null,
      success: true,
      tiers: [
        {
          name: "five_hour",
          utilization: 92,
          resetsAt: new Date(Date.now() + 60 * 60 * 1000).toISOString(),
        },
      ],
      extraUsage: null,
      resetCredits: null,
      resetCreditsError: null,
      error: null,
      queriedAt: Date.now(),
    });
    mockedUseUsageSummary.mockReturnValue({
      data: {
        totalRequests: 8,
        totalCost: "0",
        totalInputTokens: 72000,
        totalOutputTokens: 18000,
        totalCacheCreationTokens: 0,
        totalCacheReadTokens: 9000,
        successRate: 100,
        realTotalTokens: 99000,
        cacheHitRate: 0.4,
      },
      isFetching: false,
      refetch: vi.fn(),
    } as any);
    mockedUseModelStats.mockReturnValue({
      data: [
        {
          model: "gpt-5.6-terra",
          requestCount: 5,
          totalTokens: 80000,
          totalCost: "0",
          avgCostPerRequest: "0",
        },
      ],
      refetch: vi.fn(),
    } as any);

    render(<CodexUsagePage />);

    expect(screen.getByText("Current usage pace")).toBeInTheDocument();
    expect(
      screen.getByText("Model distribution over the last 7 days"),
    ).toBeInTheDocument();
    expect(screen.getByText("gpt-5.6-terra")).toBeInTheDocument();
    expect(screen.getByText("Local log scope")).toBeInTheDocument();
    expect(
      screen.getByText(/May deplete before reset at the current pace/),
    ).toBeInTheDocument();
  });

  it("can sync a configured device before it has any quota reports", async () => {
    const user = userEvent.setup();
    const sync = vi.fn().mockResolvedValue(undefined);
    const refetchQuota = vi.fn();
    mockQuotaResult(undefined, false, refetchQuota);
    mockEmptyQuotaCollaboration(true, sync);

    render(<CodexUsagePage />);

    expect(
      screen.getByText(/Sync device reports to add this device/),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "Sync device reports" }),
    );
    expect(sync).toHaveBeenCalledTimes(1);
    expect(refetchQuota).not.toHaveBeenCalled();
  });

  it("guides an unconfigured device and saves enforce only after acknowledgement", async () => {
    const user = userEvent.setup();
    mockedSettingsApi.patch.mockResolvedValue(undefined);
    mockQuotaResult({
      tool: "codex",
      credentialStatus: "valid",
      credentialMessage: null,
      success: true,
      tiers: [],
      extraUsage: null,
      resetCredits: null,
      resetCreditsError: null,
      error: null,
      queriedAt: Date.now(),
    });

    render(<CodexUsagePage />);

    expect(
      screen.getByText(
        "Enable WebDAV or S3 in Settings before syncing other devices.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "Device reports appear here after collaboration is configured and synced.",
      ),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Enforce" }));
    expect(screen.getByText("Enable enforce mode?")).toBeInTheDocument();
    expect(
      screen.getByText(
        /Native Codex App, CLI, or other requests outside this gateway are unaffected/,
      ),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "I understand; enable enforce" }),
    );

    await waitFor(() => {
      expect(mockedSettingsApi.patch).toHaveBeenCalledWith({
        quotaCollaboration: {
          deviceName: "测试设备",
          mode: "enforce",
          enforceRemainingPercent: 20,
        },
      });
    });
    expect(invalidateQueries).toHaveBeenCalledTimes(2);
  });
});
