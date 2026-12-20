import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderHook, act, waitFor } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  useRequestHealthDiagnostics,
  useRequestHealthOverview,
} from "@/hooks/useRequestHealthDiagnostics";
import type {
  RequestHealthOverview,
  RequestHealthSnapshot,
  ThroughputMinutes,
} from "@/types/proxy";

const getRequestHealthDiagnosticsMock = vi.fn();
const getRequestHealthOverviewMock = vi.fn();

vi.mock("@/lib/api/proxy", () => ({
  proxyApi: {
    getRequestHealthDiagnostics: (...args: unknown[]) =>
      getRequestHealthDiagnosticsMock(...args),
    getRequestHealthOverview: (...args: unknown[]) =>
      getRequestHealthOverviewMock(...args),
  },
}));

const snapshot: RequestHealthSnapshot = {
  config: {
    enabled: true,
    optimizationMode: "diagnose",
    largeRequestThresholdBytes: 64 * 1024,
    maxCodexInputTokens: 128_000,
    reviewMode: "first_large_request",
    reviewTimeoutSeconds: 30,
    summarizeAndRestartEnabled: false,
    windowsNotificationsEnabled: false,
    windowsNotificationSnoozeHours: 4,
    windowsNotificationsSnoozedUntilMs: null,
  },
  diagnostics: [],
};

const snapshotWithDiagnostic: RequestHealthSnapshot = {
  ...snapshot,
  diagnostics: [
    {
      generatedAt: "2026-01-01T00:00:00Z",
      traceId: null,
      sessionId: "test-session",
      appType: "codex",
      providerId: "test-provider",
      providerName: "Test provider",
      model: "test-model",
      endpoint: "/v1/responses",
      clientRequestBytes: 1024,
      originalBytes: 1024,
      optimizedBytes: 1024,
      bytesRemoved: 0,
      thresholdBytes: 65_536,
      thresholdExceeded: false,
      estimatedInputTokens: 256,
      maxInputTokens: 128_000,
      tokenLimitExceeded: false,
      blocked: false,
      itemCount: 1,
      largestItemBytes: 1024,
      largestItemCategory: null,
      mediaBytes: 0,
      mediaItems: 0,
      mediaDominated: false,
      dominantCategory: null,
      recommendedAction: "none",
      optimizationMode: "diagnose",
      optimizationApplied: false,
      compactionRequest: false,
      compactionRecommended: false,
      sessionClientProvided: true,
      findings: [],
      breakdown: [],
    },
  ],
};

function createWrapper() {
  const client = new QueryClient();
  return function Wrapper({ children }: PropsWithChildren) {
    return (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
  };
}

describe("useRequestHealthOverview", () => {
  const captured: RequestHealthOverview = {
    capturedAt: "2026-12-06T08:00:00Z",
    requestLog: { loggingEnabled: false, metrics: null },
    retries: null,
    lifecycle: {
      history: null,
      recovery: {
        owner: "rust",
        enabled: false,
        restartAttempts: null,
        windowMinutes: 30,
      },
    },
  };

  beforeEach(() => {
    getRequestHealthOverviewMock.mockReset();
  });

  it("loads only in the active view and retains the captured snapshot on refresh failure", async () => {
    getRequestHealthOverviewMock
      .mockResolvedValueOnce(captured)
      .mockRejectedValueOnce(new Error("diagnostics read failed"));
    const { result, rerender } = renderHook(
      ({ active }) => useRequestHealthOverview(active),
      { initialProps: { active: false }, wrapper: createWrapper() },
    );

    expect(getRequestHealthOverviewMock).not.toHaveBeenCalled();
    rerender({ active: true });
    await waitFor(() => expect(result.current.data).toEqual(captured));
    expect(getRequestHealthOverviewMock).toHaveBeenNthCalledWith(1, 1, "all");
    await act(async () => {
      await result.current.refresh();
    });
    await waitFor(() => expect(result.current.failed).toBe(true));
    expect(result.current.data).toEqual(captured);
    expect(getRequestHealthOverviewMock).toHaveBeenCalledTimes(2);
  });

  it("requests the selected throughput window and hides prior throughput during the switch", async () => {
    const coverage = { scannedRows: 0, sampleCapped: false };
    const minute = {
      currentMinutes: 1 as const,
      baselineHours: 24,
      weekHours: 168,
      scanLimit: 4096,
      minimumSamples: 10,
      slowdownThresholdPercent: 25,
      minimumOutputTokens: 8,
      minimumOutputDurationMs: 100,
      coverage: { current: coverage, baseline: coverage, week: coverage },
      cohorts: [],
    };
    let resolveHour!: (value: RequestHealthOverview) => void;
    getRequestHealthOverviewMock
      .mockResolvedValueOnce({ ...captured, throughput: minute })
      .mockReturnValueOnce(
        new Promise<RequestHealthOverview>((resolve) => {
          resolveHour = resolve;
        }),
      );
    const { result, rerender } = renderHook(
      (minutes: ThroughputMinutes) => useRequestHealthOverview(true, minutes),
      { initialProps: 1, wrapper: createWrapper() },
    );

    await waitFor(() =>
      expect(result.current.data?.throughput?.currentMinutes).toBe(1),
    );
    rerender(60);
    expect(getRequestHealthOverviewMock).toHaveBeenNthCalledWith(2, 60, "all");
    expect(result.current.isRefreshing).toBe(true);
    expect(result.current.data?.requestLog).toEqual(captured.requestLog);
    expect(result.current.data?.throughput).toBeUndefined();

    await act(async () => {
      resolveHour({
        ...captured,
        throughput: { ...minute, currentMinutes: 60 },
      });
    });
    await waitFor(() =>
      expect(result.current.data?.throughput?.currentMinutes).toBe(60),
    );
  });

  it("includes the selected agent scope in the query key and request", async () => {
    getRequestHealthOverviewMock
      .mockResolvedValueOnce(captured)
      .mockResolvedValueOnce({ ...captured, capturedAt: "2026-12-06T09:00:00Z" });
    const { result, rerender } = renderHook(
      ({ scope }: { scope: "all" | "main" | "subagent" }) =>
        useRequestHealthOverview(true, 1, scope),
      { initialProps: { scope: "all" }, wrapper: createWrapper() },
    );

    await waitFor(() => expect(result.current.data).toEqual(captured));
    rerender({ scope: "subagent" });
    await waitFor(() =>
      expect(result.current.data?.capturedAt).toBe("2026-12-06T09:00:00Z"),
    );

    expect(getRequestHealthOverviewMock).toHaveBeenNthCalledWith(1, 1, "all");
    expect(getRequestHealthOverviewMock).toHaveBeenNthCalledWith(
      2,
      1,
      "subagent",
    );
  });

  it("deduplicates simultaneous overview reads when no snapshot is cached", async () => {
    getRequestHealthOverviewMock.mockResolvedValue(captured);
    const wrapper = createWrapper();
    const first = renderHook(() => useRequestHealthOverview(true), { wrapper });
    const second = renderHook(() => useRequestHealthOverview(true), { wrapper });

    await waitFor(() => {
      expect(first.result.current.data).toEqual(captured);
      expect(second.result.current.data).toEqual(captured);
    });
    expect(getRequestHealthOverviewMock).toHaveBeenCalledTimes(1);
  });
});

describe("useRequestHealthDiagnostics", () => {
  beforeEach(() => {
    getRequestHealthDiagnosticsMock.mockReset();
  });

  it("loads automatically only while enabled and supports manual refresh", async () => {
    getRequestHealthDiagnosticsMock.mockResolvedValue(snapshot);
    const { result, rerender } = renderHook(
      ({ enabled }) => useRequestHealthDiagnostics(enabled),
      { initialProps: { enabled: false }, wrapper: createWrapper() },
    );

    expect(getRequestHealthDiagnosticsMock).not.toHaveBeenCalled();

    rerender({ enabled: true });
    await waitFor(() => expect(result.current.snapshot).toEqual(snapshot));
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);
    expect(result.current.isRefreshing).toBe(false);

    await act(async () => {
      await result.current.refresh();
    });
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(2);
  });

  it("clears the loading state when a refresh fails", async () => {
    getRequestHealthDiagnosticsMock.mockRejectedValue(new Error("offline"));
    const { result } = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper: createWrapper(),
    });

    await waitFor(() => expect(result.current.isRefreshing).toBe(false));
    expect(result.current.snapshot).toBeUndefined();
    await waitFor(() => expect(result.current.error).toBe("offline"));
  });

  it("keeps the newest result when overlapping refreshes finish out of order", async () => {
    let finishFirst!: (value: RequestHealthSnapshot) => void;
    let finishSecond!: (value: RequestHealthSnapshot) => void;
    getRequestHealthDiagnosticsMock
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finishFirst = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finishSecond = resolve;
          }),
      );
    const { result } = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper: createWrapper(),
    });
    let secondRefresh!: Promise<void>;
    act(() => {
      secondRefresh = result.current.refresh();
    });
    await waitFor(() =>
      expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(2),
    );
    const newest = {
      ...snapshot,
      config: { ...snapshot.config, maxCodexInputTokens: 200_000 },
    };

    await act(async () => {
      finishSecond(newest);
      await secondRefresh;
    });
    await waitFor(() => expect(result.current.snapshot).toEqual(newest));
    await act(async () => finishFirst(snapshot));
    await waitFor(() => expect(result.current.snapshot).toEqual(newest));
    expect(result.current.isRefreshing).toBe(false);
  });

  it("ignores a pending refresh after the diagnostics view is closed", async () => {
    let finish!: (value: RequestHealthSnapshot) => void;
    getRequestHealthDiagnosticsMock.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    const { result, rerender } = renderHook(
      ({ enabled }) => useRequestHealthDiagnostics(enabled),
      { initialProps: { enabled: true }, wrapper: createWrapper() },
    );

    expect(result.current.isRefreshing).toBe(true);
    rerender({ enabled: false });
    expect(result.current.isRefreshing).toBe(false);
    await act(async () => finish(snapshot));
    expect(result.current.snapshot).toBeUndefined();
  });

  it("does not dispatch a replacement refresh after the last active view closes", async () => {
    getRequestHealthDiagnosticsMock.mockImplementationOnce(
      () => new Promise<RequestHealthSnapshot>(() => {}),
    );
    getRequestHealthDiagnosticsMock.mockResolvedValue(snapshot);
    const { result, rerender } = renderHook(
      ({ enabled }) => useRequestHealthDiagnostics(enabled),
      { initialProps: { enabled: true }, wrapper: createWrapper() },
    );
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);

    const refresh = result.current.refresh();
    rerender({ enabled: false });
    await act(async () => refresh);

    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);
    expect(result.current.snapshot).toBeUndefined();
  });

  it("does not clear the current loading state when an older refresh finishes", async () => {
    let finishFirst!: (value: RequestHealthSnapshot) => void;
    let finishSecond!: (value: RequestHealthSnapshot) => void;
    getRequestHealthDiagnosticsMock
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finishFirst = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finishSecond = resolve;
          }),
      );
    const { result } = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper: createWrapper(),
    });
    let secondRefresh!: Promise<void>;
    act(() => {
      secondRefresh = result.current.refresh();
    });
    await waitFor(() =>
      expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(2),
    );

    await act(async () => finishFirst(snapshot));
    expect(result.current.isRefreshing).toBe(true);
    expect(result.current.snapshot).toBeUndefined();
    await act(async () => {
      finishSecond(snapshot);
      await secondRefresh;
    });
    await waitFor(() => expect(result.current.isRefreshing).toBe(false));
  });

  it("keeps canonical saved config when a pre-save refresh finishes later", async () => {
    let finish!: (value: RequestHealthSnapshot) => void;
    getRequestHealthDiagnosticsMock.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    const { result } = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper: createWrapper(),
    });
    const savedConfig = { ...snapshot.config, enabled: false };

    await act(async () => result.current.acceptSavedConfig(savedConfig));
    await waitFor(() =>
      expect(result.current.snapshot?.config).toEqual(savedConfig),
    );
    expect(result.current.isRefreshing).toBe(false);
    await act(async () => finish(snapshot));
    await waitFor(() =>
      expect(result.current.snapshot?.config).toEqual(savedConfig),
    );
  });

  it("clears recorded diagnostics in a separately mounted status view on disable", async () => {
    getRequestHealthDiagnosticsMock.mockResolvedValue(snapshotWithDiagnostic);
    const wrapper = createWrapper();
    const settings = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper,
    });
    const status = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper,
    });
    await waitFor(() =>
      expect(status.result.current.snapshot?.diagnostics).toHaveLength(1),
    );

    const config = { ...snapshot.config, enabled: false };
    await act(async () => settings.result.current.acceptSavedConfig(config));

    await waitFor(() => {
      expect(settings.result.current.snapshot).toEqual({
        config,
        diagnostics: [],
      });
      expect(status.result.current.snapshot).toEqual({
        config,
        diagnostics: [],
      });
    });
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);
  });

  it("keeps a peer's pre-save IPC response from restoring enabled diagnostics", async () => {
    let finish!: (value: RequestHealthSnapshot) => void;
    const pending = new Promise<RequestHealthSnapshot>((resolve) => {
      finish = resolve;
    });
    getRequestHealthDiagnosticsMock.mockReturnValue(pending);
    const wrapper = createWrapper();
    const status = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper,
    });
    const settings = renderHook(() => useRequestHealthDiagnostics(false), {
      wrapper,
    });
    expect(status.result.current.isRefreshing).toBe(true);

    const config = { ...snapshot.config, enabled: false };
    await act(async () => settings.result.current.acceptSavedConfig(config));
    await act(async () => finish(snapshotWithDiagnostic));

    await waitFor(() =>
      expect(status.result.current.snapshot).toEqual({
        config,
        diagnostics: [],
      }),
    );
    expect(status.result.current.isRefreshing).toBe(false);
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);
  });

  it("keeps a shared refresh running while a second view is still active", async () => {
    let finish!: (value: RequestHealthSnapshot) => void;
    const pending = new Promise<RequestHealthSnapshot>((resolve) => {
      finish = resolve;
    });
    getRequestHealthDiagnosticsMock.mockReturnValue(pending);
    const wrapper = createWrapper();
    const status = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper,
    });
    const settings = renderHook(
      ({ enabled }) => useRequestHealthDiagnostics(enabled),
      { initialProps: { enabled: true }, wrapper },
    );

    settings.rerender({ enabled: false });
    expect(settings.result.current.isRefreshing).toBe(false);
    expect(status.result.current.isRefreshing).toBe(true);
    await act(async () => finish(snapshot));

    await waitFor(() =>
      expect(status.result.current.snapshot).toEqual(snapshot),
    );
    expect(getRequestHealthDiagnosticsMock).toHaveBeenCalledTimes(1);
  });

  it("preserves the last usable snapshot on failure and clears errors on retry", async () => {
    getRequestHealthDiagnosticsMock
      .mockResolvedValueOnce(snapshot)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce(snapshot);
    const { result } = renderHook(() => useRequestHealthDiagnostics(true), {
      wrapper: createWrapper(),
    });
    await waitFor(() => expect(result.current.snapshot).toEqual(snapshot));

    await act(async () => result.current.refresh());
    await waitFor(() => expect(result.current.error).toBe("offline"));
    expect(result.current.snapshot).toEqual(snapshot);
    await act(async () => result.current.refresh());
    await waitFor(() => expect(result.current.error).toBeNull());
    expect(result.current.snapshot).toEqual(snapshot);
  });
});
