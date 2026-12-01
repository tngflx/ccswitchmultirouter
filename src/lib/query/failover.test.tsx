import { act, renderHook } from "@testing-library/react";
import type { ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { failoverApi } from "@/lib/api/failover";
import {
  useAddToFailoverQueue,
  useRemoveFromFailoverQueue,
  useResetCircuitBreaker,
  useSetAutoFailoverEnabled,
} from "./failover";
import { proxyKeys } from "./proxy";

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
  const queue = ["failoverQueue", "codex"];
  const availableProviders = ["availableProvidersForFailover", "codex"];
  const providerReads = ["providers", "codex"];
  const adaptationSummaries = ["codex-provider-adaptation-summaries"];
  const projection = ["orchestration", "projection"];

  it.each([
    {
      name: "lets the switch event refresh providers after enabling",
      enabled: true,
      fails: false,
      expectedKeys: [flag, queue, availableProviders, proxyKeys.status],
    },
    {
      name: "refreshes only the failover flag after disabling",
      enabled: false,
      fails: false,
      expectedKeys: [flag],
    },
    {
      name: "reconciles a failed enable that might have changed providers",
      enabled: true,
      fails: true,
      expectedKeys: [
        flag,
        queue,
        availableProviders,
        proxyKeys.status,
        providerReads,
        adaptationSummaries,
        projection,
      ],
    },
  ])("$name", async ({ enabled, fails, expectedKeys }) => {
    const { client, wrapper } = createWrapper();
    client.setQueryData(flag, !enabled);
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
      expect(invalidate.mock.calls).toHaveLength(expectedKeys.length - 1);
      expect(
        invalidate.mock.calls.slice(0, 4).map(([filters]) => filters?.queryKey),
      ).toEqual(expectedKeys.slice(0, 4));
      expectGroupedCodexProviderRefresh(invalidate.mock.calls, 4);
      expect(invalidate.mock.calls[5]?.[0]).toEqual({
        queryKey: projection,
      });
    } else {
      expect(
        invalidate.mock.calls.map(([filters]) => filters?.queryKey),
      ).toEqual(expectedKeys);
    }
    expect(client.getQueryData(flag)).toBe(fails ? !enabled : enabled);
  });
});
