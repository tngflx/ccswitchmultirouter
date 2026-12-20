import { act, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { toast } from "sonner";
import { failoverApi } from "@/lib/api/failover";
import {
  useAddToFailoverQueue,
  useRemoveFromFailoverQueue,
  useResetCircuitBreaker,
  useSetAutoFailoverEnabled,
} from "./failover";
import { proxyKeys } from "./proxy";

vi.mock("sonner", () => ({ toast: { error: vi.fn(), success: vi.fn() } }));

vi.mock("@/lib/api/failover", () => ({
  failoverApi: {
    addToFailoverQueue: vi.fn(),
    removeFromFailoverQueue: vi.fn(),
    resetCircuitBreaker: vi.fn(),
    setAutoFailoverEnabled: vi.fn(),
  },
}));

function createWrapper() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return { client, wrapper };
}

function expectGroupedCodexProviderRefresh(
  calls: ReadonlyArray<ReadonlyArray<unknown>>,
  index: number,
) {
  const filters = calls[index]?.[0] as
    | {
        queryKey?: readonly unknown[];
        predicate?: (query: { queryKey: readonly unknown[] }) => boolean;
      }
    | undefined;

  expect(filters?.queryKey).toBeUndefined();
  expect(filters?.predicate?.({ queryKey: ["providers", "codex"] })).toBe(true);
  expect(
    filters?.predicate?.({ queryKey: ["codex-provider-adaptation-summaries"] }),
  ).toBe(true);
  expect(
    filters?.predicate?.({ queryKey: ["orchestration", "projection"] }),
  ).toBe(false);
}

describe("failover queue mutations", () => {
  beforeEach(() => {
    vi.mocked(failoverApi.addToFailoverQueue).mockReset();
    vi.mocked(failoverApi.removeFromFailoverQueue).mockReset();
    vi.mocked(failoverApi.resetCircuitBreaker).mockReset();
  });

  it("serializes add and remove writes across mutation hook instances", async () => {
    let finishAdd!: () => void;
    const addPending = new Promise<void>((resolve) => {
      finishAdd = resolve;
    });
    vi.mocked(failoverApi.addToFailoverQueue).mockReturnValue(addPending);
    vi.mocked(failoverApi.removeFromFailoverQueue).mockResolvedValue();

    const { wrapper } = createWrapper();
    const { result: add } = renderHook(() => useAddToFailoverQueue(), {
      wrapper,
    });
    const { result: remove } = renderHook(() => useRemoveFromFailoverQueue(), {
      wrapper,
    });

    let addPromise!: Promise<unknown>;
    let removePromise!: Promise<unknown>;
    await act(async () => {
      addPromise = add.current.mutateAsync({
        appType: "claude",
        providerId: "provider-a",
      });
      removePromise = remove.current.mutateAsync({
        appType: "claude",
        providerId: "provider-a",
      });
      await vi.waitFor(() =>
        expect(failoverApi.addToFailoverQueue).toHaveBeenCalledOnce(),
      );
    });

    expect(failoverApi.removeFromFailoverQueue).not.toHaveBeenCalled();

    await act(async () => {
      finishAdd();
      await Promise.all([addPromise, removePromise]);
    });
    expect(failoverApi.removeFromFailoverQueue).toHaveBeenCalledWith(
      "claude",
      "provider-a",
    );
  });

  it.each([
    ["add", "unavailable", "添加失败"],
    ["remove", "unavailable", "移除失败"],
    [
      "remove",
      "failover.last_provider",
      "请先添加其他供应商到队列或关闭自动故障转移，再移除最后一个供应商。",
    ],
  ])("reports a rejected %s once (%s)", async (action, error, message) => {
    const { client, wrapper } = createWrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    const adding = action === "add";
    const api = adding
      ? failoverApi.addToFailoverQueue
      : failoverApi.removeFromFailoverQueue;
    vi.mocked(api).mockRejectedValueOnce(error);
    const { result } = renderHook(
      adding ? useAddToFailoverQueue : useRemoveFromFailoverQueue,
      { wrapper },
    );
    await act(async () => {
      await expect(
        result.current.mutateAsync({ appType: "codex", providerId: "p1" }),
      ).rejects.toBe(error);
    });
    expect(toast.error).toHaveBeenCalledOnce();
    expect(toast.error).toHaveBeenCalledWith(message);
    expect(invalidate).not.toHaveBeenCalled();
  });

  it("refreshes Codex write views after adding a provider", async () => {
    const { client, wrapper } = createWrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    vi.mocked(failoverApi.addToFailoverQueue).mockResolvedValue(undefined);
    const { result } = renderHook(() => useAddToFailoverQueue(), { wrapper });

    await act(async () => {
      await result.current.mutateAsync({
        appType: "codex",
        providerId: "p1",
      });
    });

    expect(invalidate.mock.calls).toHaveLength(4);
    expect(invalidate.mock.calls[0]?.[0]).toEqual({
      queryKey: ["failoverQueue", "codex"],
    });
    expect(invalidate.mock.calls[1]?.[0]).toEqual({
      queryKey: ["availableProvidersForFailover", "codex"],
    });
    expectGroupedCodexProviderRefresh(invalidate.mock.calls, 2);
    expect(invalidate.mock.calls[3]?.[0]).toEqual({
      queryKey: ["orchestration", "projection"],
    });
  });

  it("refreshes Codex write views after removing a provider", async () => {
    const { client, wrapper } = createWrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    vi.mocked(failoverApi.removeFromFailoverQueue).mockResolvedValue(undefined);
    const { result } = renderHook(() => useRemoveFromFailoverQueue(), {
      wrapper,
    });

    await act(async () => {
      await result.current.mutateAsync({
        appType: "codex",
        providerId: "p1",
      });
    });

    expect(invalidate.mock.calls).toHaveLength(6);
    expect(invalidate.mock.calls[0]?.[0]).toEqual({
      queryKey: ["failoverQueue", "codex"],
    });
    expect(invalidate.mock.calls[1]?.[0]).toEqual({
      queryKey: ["availableProvidersForFailover", "codex"],
    });
    expectGroupedCodexProviderRefresh(invalidate.mock.calls, 2);
    expect(invalidate.mock.calls[3]?.[0]).toEqual({
      queryKey: ["orchestration", "projection"],
    });
    expect(invalidate.mock.calls[4]?.[0]).toEqual({
      queryKey: ["providerHealth", "codex"],
    });
    expect(invalidate.mock.calls[5]?.[0]).toEqual({
      queryKey: ["circuitBreakerStats", "p1", "codex"],
    });
  });

  it("refreshes Codex write views after resetting a circuit breaker", async () => {
    const { client, wrapper } = createWrapper();
    const invalidate = vi.spyOn(client, "invalidateQueries");
    vi.mocked(failoverApi.resetCircuitBreaker).mockResolvedValue(undefined);
    const { result } = renderHook(() => useResetCircuitBreaker(), { wrapper });

    await act(async () => {
      await result.current.mutateAsync({
        appType: "codex",
        providerId: "p1",
      });
    });

    expect(invalidate.mock.calls).toHaveLength(4);
    expect(invalidate.mock.calls[0]?.[0]).toEqual({
      queryKey: ["providerHealth", "codex"],
    });
    expectGroupedCodexProviderRefresh(invalidate.mock.calls, 1);
    expect(invalidate.mock.calls[2]?.[0]).toEqual({
      queryKey: ["orchestration", "projection"],
    });
    expect(invalidate.mock.calls[3]?.[0]).toEqual({
      queryKey: proxyKeys.status,
    });
  });
});

describe("failover toggle cache refresh", () => {
  const flag = ["autoFailoverEnabled", "codex"];
  const appConfig = proxyKeys.appConfig("codex");
  const queue = ["failoverQueue", "codex"];
  const availableProviders = ["availableProvidersForFailover", "codex"];
  const projection = ["orchestration", "projection"];

  it.each([
    {
      name: "lets the switch event refresh providers after enabling",
      enabled: true,
      fails: false,
      expectedKeys: [
        flag,
        appConfig,
        queue,
        availableProviders,
        proxyKeys.status,
      ],
    },
    {
      name: "refreshes both policy reads after disabling",
      enabled: false,
      fails: false,
      expectedKeys: [flag, appConfig],
    },
    {
      name: "reconciles a failed enable that might have changed providers",
      enabled: true,
      fails: true,
      expectedKeys: [
        flag,
        appConfig,
        queue,
        availableProviders,
        proxyKeys.status,
      ],
    },
  ])("$name", async ({ enabled, fails, expectedKeys }) => {
    const { client, wrapper } = createWrapper();
    client.setQueryData(flag, !enabled);
    client.setQueryData(appConfig, { autoFailoverEnabled: !enabled });
    const otherConfig = proxyKeys.appConfig("claude");
    client.setQueryData(otherConfig, { autoFailoverEnabled: !enabled });
    const invalidate = vi.spyOn(client, "invalidateQueries");
    const { result } = renderHook(() => useSetAutoFailoverEnabled(), {
      wrapper,
    });
    const apiCall = vi.mocked(failoverApi.setAutoFailoverEnabled);
    const error = new Error("Setting failed");
    if (fails) apiCall.mockRejectedValueOnce(error);
    else apiCall.mockResolvedValueOnce(undefined);

    await act(async () => {
      const update = result.current.mutateAsync({ appType: "codex", enabled });
      if (fails) await expect(update).rejects.toBe(error);
      else await update;
    });

    if (fails) {
      expect(invalidate.mock.calls).toHaveLength(expectedKeys.length + 2);
      expect(
        invalidate.mock.calls
          .slice(0, expectedKeys.length)
          .map(([filters]) => filters?.queryKey),
      ).toEqual(expectedKeys);
      expectGroupedCodexProviderRefresh(
        invalidate.mock.calls,
        expectedKeys.length,
      );
      expect(invalidate.mock.calls[expectedKeys.length + 1]?.[0]).toEqual({
        queryKey: projection,
      });
    } else {
      expect(
        invalidate.mock.calls.map(([filters]) => filters?.queryKey),
      ).toEqual(expectedKeys);
    }
    expect(client.getQueryData(flag)).toBe(fails ? !enabled : enabled);
    expect(client.getQueryState(appConfig)?.isInvalidated).toBe(true);
    expect(client.getQueryState(otherConfig)?.isInvalidated).toBe(false);
  });
});
