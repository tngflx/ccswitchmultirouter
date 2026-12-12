import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from "@tanstack/react-query";
import { act, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { usageApi } from "@/lib/api";
import { useUsageQuery } from "@/lib/query/queries";
import { usageKeys } from "@/lib/query/usage";
import { useUsageEventBridge } from "./useUsageEventBridge";

type EventHandler = (event: { payload: unknown }) => void;

const listeners = vi.hoisted(() => new Map<string, EventHandler>());
const unlisten = vi.hoisted(() => vi.fn());
const listenMock = vi.hoisted(() =>
  vi.fn(async (event: string, handler: EventHandler) => {
    listeners.set(event, handler);
    return unlisten;
  }),
);

vi.mock("@tauri-apps/api/event", () => ({
  listen: listenMock,
}));

function Bridge() {
  useUsageEventBridge();
  return null;
}

function renderBridge(queryClient = new QueryClient()) {
  return render(
    <QueryClientProvider client={queryClient}>
      <Bridge />
    </QueryClientProvider>,
  );
}

describe("useUsageEventBridge", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    listeners.clear();
    unlisten.mockReset();
    listenMock.mockReset();
    listenMock.mockImplementation(
      async (event: string, handler: EventHandler) => {
        listeners.set(event, handler);
        return unlisten;
      },
    );
  });

  it("invalidates only collector status and session stats for a newer collection event", async () => {
    const queryClient = new QueryClient();
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
    renderBridge(queryClient);

    await waitFor(() =>
      expect(listeners.get("session-collection-updated")).toBeTypeOf(
        "function",
      ),
    );
    listeners.get("session-collection-updated")?.({
      payload: { revision: 2, phase: "idle", imported: 0 },
    });

    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["usage", "session-collection-status"],
    });
    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["usage", "codex-subagent-stats"],
    });
  });

  it("drops an out-of-order collector notification", async () => {
    const queryClient = new QueryClient();
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
    renderBridge(queryClient);

    await waitFor(() =>
      expect(listeners.get("session-collection-updated")).toBeTypeOf(
        "function",
      ),
    );
    const listener = listeners.get("session-collection-updated")!;
    listener({ payload: { revision: 5, phase: "idle", imported: 0 } });
    listener({ payload: { revision: 4, phase: "running" } });

    expect(invalidateQueries).toHaveBeenCalledTimes(2);
  });

  it("refreshes usage and Sub-Agent stats once for a collection that imports rows", async () => {
    const queryClient = new QueryClient();
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
    renderBridge(queryClient);
    await waitFor(() => expect(listenMock).toHaveBeenCalledTimes(2));

    const collection = listeners.get("session-collection-updated")!;
    collection({ payload: { revision: 1, phase: "running", imported: 0 } });
    collection({ payload: { revision: 2, phase: "degraded", imported: 4 } });
    listeners.get("usage-log-recorded")!({ payload: null });

    const statusKey = ["usage", "session-collection-status"];
    expect(
      invalidateQueries.mock.calls.map(([filters]) => filters?.queryKey),
    ).toEqual([statusKey, statusKey, ["usage"]]);
    const usageRefresh = invalidateQueries.mock.calls[2][0]?.predicate;
    const cache = queryClient.getQueryCache();
    const status = cache.build<unknown>(queryClient, { queryKey: statusKey });
    const stats = cache.build<unknown>(queryClient, {
      queryKey: ["usage", "codex-subagent-stats"],
    });
    expect(usageRefresh?.(status)).toBe(false);
    expect(usageRefresh?.(stats)).toBe(true);
  });

  it("refreshes local usage after each recorded log without rerunning an active provider quota script", async () => {
    const queryClient = new QueryClient();
    const queryQuota = vi
      .spyOn(usageApi, "query")
      .mockResolvedValue({ success: true, data: [] });
    const queryRecentRate = vi.fn().mockResolvedValue(0);
    const scriptKey = usageKeys.script("summary", "codex");
    const recentRateKey = usageKeys.recentRate("codex");

    function ActiveQueries() {
      useUsageQuery("summary", "codex");
      useQuery({ queryKey: recentRateKey, queryFn: queryRecentRate });
      return <Bridge />;
    }

    render(
      <QueryClientProvider client={queryClient}>
        <ActiveQueries />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(queryClient.getQueryState(scriptKey)?.status).toBe("success");
      expect(queryClient.getQueryState(recentRateKey)?.status).toBe("success");
      expect(queryQuota).toHaveBeenCalledOnce();
      expect(queryRecentRate).toHaveBeenCalledOnce();
    });

    const publish = listeners.get("usage-log-recorded")!;
    for (const expectedLocalQueries of [2, 3]) {
      await act(async () => publish({ payload: null }));
      await waitFor(() =>
        expect(queryRecentRate).toHaveBeenCalledTimes(expectedLocalQueries),
      );
      expect(queryQuota).toHaveBeenCalledOnce();
    }
  });

  it("unsubscribes an asynchronously resolved listener after unmount", async () => {
    let resolveCollection!: (value: typeof unlisten) => void;
    listenMock
      .mockImplementationOnce(async (event: string, handler: EventHandler) => {
        listeners.set(event, handler);
        return unlisten;
      })
      .mockImplementationOnce(
        () =>
          new Promise<typeof unlisten>((resolve) => {
            resolveCollection = resolve;
          }),
      );
    const view = renderBridge();
    await waitFor(() => expect(listenMock).toHaveBeenCalledTimes(2));
    view.unmount();
    resolveCollection(unlisten);
    await waitFor(() => expect(unlisten).toHaveBeenCalledTimes(2));
  });

  it("does not invalidate after unmount even if a retained event callback fires", async () => {
    const queryClient = new QueryClient();
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");
    const view = renderBridge(queryClient);
    await waitFor(() =>
      expect(listeners.get("session-collection-updated")).toBeTypeOf(
        "function",
      ),
    );
    const listener = listeners.get("session-collection-updated")!;
    view.unmount();
    listener({ payload: { revision: 99, phase: "idle" } });

    expect(invalidateQueries).not.toHaveBeenCalled();
  });
});
