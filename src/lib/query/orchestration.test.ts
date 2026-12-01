import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import type { CodexRoutingProjectionStatus } from "@/lib/api/providers";
import {
  captureCodexProjectionQueries,
  orchestrationProjectionQuery,
  reconcileCodexProjectionCaches,
  refreshCodexProviderSelectionAfterSwitch,
  refreshQueriesAfterDatabaseReplacement,
  watchCodexProjectionProvider,
} from "./orchestration";
import {
  codexMultiRouterProjectionQueryKey,
  currentProviderQueryOptions,
} from "./queries";

const currentProviderKey = currentProviderQueryOptions("codex").queryKey;
const projectionKey = orchestrationProjectionQuery.queryKey;

function projection(
  routerProviderId: string,
  state: CodexRoutingProjectionStatus["state"],
): CodexRoutingProjectionStatus {
  return {
    schemaVersion: 2,
    routerProviderId,
    state,
    dependencyFingerprint: `${routerProviderId}-fingerprint`,
    generatedAt: "2026-01-01T00:00:00Z",
    warnings: [],
    routes: [],
  };
}

describe("Codex orchestration projection selection", () => {
  it.each(["old-router", "new-router"])(
    "reads the active projection once after restoring selection %s",
    async (routerProviderId) => {
      const queryClient = new QueryClient();
      const previous = projection("old-router", "ready");
      const restored = projection(routerProviderId, "pending");
      const readCurrent = vi.fn(async () => routerProviderId);
      const readProjection = vi.fn(async () => restored);
      queryClient.setQueryData(currentProviderKey, previous.routerProviderId);
      queryClient.setQueryData(projectionKey, previous);

      const current = new QueryObserver(queryClient, {
        ...currentProviderQueryOptions("codex"),
        queryFn: readCurrent,
        staleTime: Infinity,
      });
      const projectionStatus = new QueryObserver(queryClient, {
        ...orchestrationProjectionQuery,
        queryFn: readProjection,
        staleTime: Infinity,
      });
      const stopCurrent = current.subscribe(() => {});
      const stopProjection = projectionStatus.subscribe(() => {});
      const stopWatching = watchCodexProjectionProvider(queryClient);

      try {
        await refreshQueriesAfterDatabaseReplacement(queryClient);
        expect(readCurrent).toHaveBeenCalledOnce();
        expect(readProjection).toHaveBeenCalledOnce();
        expect(queryClient.getQueryData(projectionKey)).toEqual(restored);
      } finally {
        stopWatching();
        stopCurrent();
        stopProjection();
        queryClient.clear();
      }
    },
  );

  it("drops the old provider's projection and reads the new one only once", async () => {
    const queryClient = new QueryClient();
    const previous = projection("old-router", "ready");
    const next = projection("new-router", "pending");
    const oldRouterKey = codexMultiRouterProjectionQueryKey(
      previous.routerProviderId,
    );
    const newRouterKey = codexMultiRouterProjectionQueryKey(
      next.routerProviderId,
    );
    const unrelatedRouterKey = codexMultiRouterProjectionQueryKey("unrelated");
    queryClient.setQueryData(currentProviderKey, previous.routerProviderId);
    queryClient.setQueryData(projectionKey, previous);
    queryClient.setQueryData(oldRouterKey, previous);
    queryClient.setQueryData(
      newRouterKey,
      projection(next.routerProviderId, "not_required"),
    );
    queryClient.setQueryData(
      unrelatedRouterKey,
      projection("unrelated", "not_required"),
    );
    const readProjection = vi.fn(async () => next);
    const observer = new QueryObserver(queryClient, {
      ...orchestrationProjectionQuery,
      queryFn: readProjection,
      staleTime: Infinity,
    });
    const stopObserver = observer.subscribe(() => undefined);
    const stopWatching = watchCodexProjectionProvider(queryClient);

    try {
      queryClient.setQueryData(currentProviderKey, next.routerProviderId);
      expect(queryClient.getQueryData(projectionKey)).toBeUndefined();
      expect(queryClient.getQueryData(oldRouterKey)).toBeUndefined();
      expect(queryClient.getQueryData(newRouterKey)).toBeUndefined();
      expect(queryClient.getQueryData(unrelatedRouterKey)).toBeDefined();

      await vi.waitFor(() =>
        expect(queryClient.getQueryData(projectionKey)).toEqual(next),
      );
      queryClient.setQueryData(currentProviderKey, next.routerProviderId);
      expect(readProjection).toHaveBeenCalledTimes(1);
    } finally {
      stopWatching();
      stopObserver();
      queryClient.clear();
    }
  });

  it("rejects a slow refresh reply across provider changes with the same final owner", async () => {
    const queryClient = new QueryClient();
    const previous = projection("router", "ready");
    const ownerKey = codexMultiRouterProjectionQueryKey(
      previous.routerProviderId,
    );
    queryClient.setQueryData(currentProviderKey, previous.routerProviderId);
    const stopWatching = watchCodexProjectionProvider(queryClient);

    try {
      const refresh = captureCodexProjectionQueries(queryClient);
      queryClient.setQueryData(currentProviderKey, "ordinary-provider");
      queryClient.setQueryData(currentProviderKey, previous.routerProviderId);
      await refresh.applyActiveProjection(previous);

      expect(queryClient.getQueryData(projectionKey)).toBeUndefined();
      expect(queryClient.getQueryData(ownerKey)).toBeUndefined();
    } finally {
      stopWatching();
      queryClient.clear();
    }
  });

  it("does not seed a superseded projection while the switch readback is pending", async () => {
    const queryClient = new QueryClient();
    const previous = projection("router", "ready");
    const ownerKey = codexMultiRouterProjectionQueryKey(
      previous.routerProviderId,
    );
    const currentOptions = currentProviderQueryOptions("codex");
    queryClient.setQueryData(currentProviderKey, previous.routerProviderId);
    let finishRead!: (id: string) => void;
    const pendingRead = new Promise<string>((resolve) => {
      finishRead = resolve;
    });
    const readCurrent = vi.fn(() => pendingRead);
    const observer = new QueryObserver(queryClient, {
      ...currentOptions,
      queryFn: readCurrent,
      staleTime: Infinity,
    });
    const stopObserver = observer.subscribe(() => undefined);
    const stopWatching = watchCodexProjectionProvider(queryClient);

    try {
      const refresh = captureCodexProjectionQueries(queryClient);
      const switched = refreshCodexProviderSelectionAfterSwitch(
        queryClient,
        "ordinary-provider",
      );
      await vi.waitFor(() => expect(readCurrent).toHaveBeenCalledTimes(1));
      const applied = refresh.applyActiveProjection(previous);
      await Promise.resolve();
      expect(queryClient.getQueryData(projectionKey)).toBeUndefined();
      expect(queryClient.getQueryData(ownerKey)).toBeUndefined();

      finishRead("ordinary-provider");
      await Promise.all([switched, applied]);
      expect(queryClient.getQueryData(projectionKey)).toBeUndefined();
      expect(queryClient.getQueryData(ownerKey)).toBeUndefined();
    } finally {
      finishRead("ordinary-provider");
      stopWatching();
      stopObserver();
      queryClient.clear();
    }
  });

  it("publishes provider-set projections to the active and owning caches", async () => {
    const queryClient = new QueryClient();
    const next = projection("router", "ready");
    const ownerKey = codexMultiRouterProjectionQueryKey(next.routerProviderId);
    queryClient.setQueryData(currentProviderKey, next.routerProviderId);

    await reconcileCodexProjectionCaches(queryClient, [next]);

    expect(queryClient.getQueryData(projectionKey)).toEqual(next);
    expect(queryClient.getQueryData(ownerKey)).toEqual(next);
    queryClient.clear();
  });

  it("leaves both active cache entries fresh when applying an inactive projection", async () => {
    const queryClient = new QueryClient();
    const active = projection("active-router", "ready");
    const inactive = projection("inactive-router", "not_required");
    const activeKey = codexMultiRouterProjectionQueryKey(
      active.routerProviderId,
    );
    const inactiveKey = codexMultiRouterProjectionQueryKey(
      inactive.routerProviderId,
    );
    queryClient.setQueryData(projectionKey, active);
    queryClient.setQueryData(activeKey, active);

    await captureCodexProjectionQueries(queryClient).applyActiveProjection(
      inactive,
      inactive.routerProviderId,
      { publishActive: false },
    );

    expect(queryClient.getQueryData(inactiveKey)).toEqual(inactive);
    expect(queryClient.getQueryData(projectionKey)).toEqual(active);
    expect(queryClient.getQueryState(projectionKey)?.isInvalidated).toBe(false);
    expect(queryClient.getQueryData(activeKey)).toEqual(active);
    expect(queryClient.getQueryState(activeKey)?.isInvalidated).toBe(false);
    queryClient.clear();
  });

  it("keeps inactive batch projections in their owner caches", async () => {
    const queryClient = new QueryClient();
    const active = projection("active-router", "ready");
    const inactive = projection("inactive-router", "pending");
    const activeKey = codexMultiRouterProjectionQueryKey(
      active.routerProviderId,
    );
    const inactiveKey = codexMultiRouterProjectionQueryKey(
      inactive.routerProviderId,
    );
    queryClient.setQueryData(currentProviderKey, active.routerProviderId);

    await reconcileCodexProjectionCaches(queryClient, [inactive, active]);

    expect(queryClient.getQueryData(projectionKey)).toEqual(active);
    expect(queryClient.getQueryData(activeKey)).toEqual(active);
    expect(queryClient.getQueryData(inactiveKey)).toEqual(inactive);
    queryClient.clear();
  });

  it("publishes a sole projection when the current provider query is not loaded", async () => {
    const queryClient = new QueryClient();
    const onlyProjection = projection("router-without-selection", "ready");
    const ownerKey = codexMultiRouterProjectionQueryKey(
      onlyProjection.routerProviderId,
    );
    queryClient.setQueryData(
      projectionKey,
      projection("stale-router", "pending"),
    );

    await reconcileCodexProjectionCaches(queryClient, [onlyProjection]);

    expect(queryClient.getQueryData(projectionKey)).toEqual(onlyProjection);
    expect(queryClient.getQueryData(ownerKey)).toEqual(onlyProjection);
    queryClient.clear();
  });
});
