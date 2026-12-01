import {
  matchQuery,
  queryOptions,
  type Query,
  type QueryClient,
} from "@tanstack/react-query";
import { orchestrationApi, providersApi } from "@/lib/api";
import type { OrchestrationSaveResult } from "@/lib/api/orchestration";
import type { CodexRoutingProjectionStatus } from "@/lib/api/providers";
import { invalidateQueriesAfterWrite } from "./invalidateAfterWrite";
import {
  codexMultiRouterProjectionQueryKey,
  codexMultiRouterProjectionQueryPrefix,
  currentProviderQueryOptions,
} from "./queries";

export const orchestrationSettingsQuery = queryOptions({
  queryKey: ["orchestration", "settings"],
  queryFn: () => orchestrationApi.getSettings(),
});

export const orchestrationProjectionQuery = queryOptions({
  queryKey: ["orchestration", "projection"],
  queryFn: () => providersApi.inspectActiveCodexMultiRouterProjection(),
});

const codexCurrentProviderKey = currentProviderQueryOptions("codex").queryKey;
const codexSelectionRevisions = new WeakMap<QueryClient, number>();
const codexProviderSwitchReads = new WeakMap<
  QueryClient,
  { providerId: string; refresh: Promise<void> }
>();

async function waitForCodexProviderSwitchRead(queryClient: QueryClient) {
  let pending = codexProviderSwitchReads.get(queryClient);
  while (pending) {
    await pending.refresh;
    pending = codexProviderSwitchReads.get(queryClient);
  }
}

export function refreshCodexProviderSelectionAfterSwitch(
  queryClient: QueryClient,
  providerId: string,
): Promise<void> {
  const pending = codexProviderSwitchReads.get(queryClient);
  if (pending?.providerId === providerId) return pending.refresh;

  const refresh = invalidateQueriesAfterWrite(queryClient, [
    ["providers", "codex"],
  ]).finally(() => {
    if (codexProviderSwitchReads.get(queryClient)?.refresh === refresh) {
      codexProviderSwitchReads.delete(queryClient);
    }
  });
  codexProviderSwitchReads.set(queryClient, { providerId, refresh });
  return refresh;
}

export function watchCodexProjectionProvider(queryClient: QueryClient) {
  const projectionKey = orchestrationProjectionQuery.queryKey;
  let previousProviderId = queryClient.getQueryData(codexCurrentProviderKey);
  return queryClient.getQueryCache().subscribe((event) => {
    if (
      event.type !== "updated" ||
      event.action.type !== "success" ||
      event.query.queryKey.length !== codexCurrentProviderKey.length ||
      !codexCurrentProviderKey.every(
        (segment, index) => event.query.queryKey[index] === segment,
      )
    ) {
      return;
    }
    const providerId = queryClient.getQueryData(codexCurrentProviderKey);
    if (providerId === previousProviderId) return;

    const oldProviderId = previousProviderId;
    previousProviderId = providerId;
    const previousProjectionId =
      queryClient.getQueryData(projectionKey)?.routerProviderId;
    if (oldProviderId === undefined && !previousProjectionId) return;
    if (oldProviderId === undefined && previousProjectionId === providerId) {
      return;
    }

    codexSelectionRevisions.set(
      queryClient,
      (codexSelectionRevisions.get(queryClient) ?? 0) + 1,
    );
    const routerIds = new Set([
      oldProviderId,
      previousProjectionId,
      providerId,
    ]);
    const keys = [
      projectionKey,
      ...Array.from(routerIds)
        .filter((id): id is string => Boolean(id))
        .map(codexMultiRouterProjectionQueryKey),
    ];
    // Drop the old owner's publication state during readback, including when
    // the active projection query is currently unmounted.
    void Promise.all(
      keys.map((queryKey) =>
        queryClient.resetQueries({ queryKey, exact: true }),
      ),
    );
  });
}

export async function refreshQueriesAfterDatabaseReplacement(
  queryClient: QueryClient,
) {
  const selection = { queryKey: codexCurrentProviderKey, exact: true };
  const isProjection = (query: Query) =>
    matchQuery({ queryKey: orchestrationProjectionQuery.queryKey }, query) ||
    matchQuery({ queryKey: codexMultiRouterProjectionQueryPrefix }, query);

  await queryClient.cancelQueries();
  await queryClient.invalidateQueries({ refetchType: "none" });

  const otherRefreshes = queryClient.refetchQueries({
    type: "active",
    predicate: (query) => !matchQuery(selection, query) && !isProjection(query),
  });
  // The selection observer can reset and reload projections for a new owner.
  // Start any remaining projection reads after that observer has run.
  await queryClient.refetchQueries({ ...selection, type: "active" });
  await Promise.all([
    otherRefreshes,
    queryClient.refetchQueries(
      {
        type: "active",
        predicate: (query) =>
          isProjection(query) &&
          (query.state.isInvalidated || query.state.fetchStatus !== "idle"),
      },
      { cancelRefetch: false },
    ),
  ]);
}

export function captureCodexProjectionQueries(queryClient: QueryClient) {
  const projectionKey = orchestrationProjectionQuery.queryKey;
  const previousSelectionRevision = codexSelectionRevisions.get(queryClient);
  const previousProviderId = queryClient.getQueryData(codexCurrentProviderKey);
  const previousActive = queryClient.getQueryState(projectionKey);
  const previousActiveId = previousActive?.data?.routerProviderId;
  const previousRouters = new Map(
    queryClient
      .getQueryCache()
      .findAll({ queryKey: codexMultiRouterProjectionQueryPrefix })
      .map(({ queryKey, state }) => [queryKey[1], state]),
  );
  const relatedProjectionKeys = (
    selectedRouterId?: string,
    updatedRouterId?: string,
    includePreviousActive = true,
  ) =>
    Array.from(
      new Set([
        includePreviousActive ? previousActiveId : undefined,
        selectedRouterId,
      ]),
    )
      .filter((id): id is string => Boolean(id && id !== updatedRouterId))
      .map(codexMultiRouterProjectionQueryKey);

  return {
    async applyActiveProjection(
      status: CodexRoutingProjectionStatus | null,
      selectedRouterToRefresh?: string,
      options: { publishActive?: boolean } = {},
    ) {
      const publishActive = options.publishActive !== false;
      const ownerId = status?.routerProviderId;
      const ownerKey = ownerId && codexMultiRouterProjectionQueryKey(ownerId);
      const queries = [
        ...(publishActive
          ? [{ key: projectionKey, before: previousActive }]
          : []),
        ...(ownerKey
          ? [{ key: ownerKey, before: previousRouters.get(ownerId) }]
          : []),
      ];
      const cacheChanged = () =>
        queries.some(({ key, before }) => {
          const current = queryClient.getQueryState(key);
          return (
            current?.data !== before?.data ||
            (current?.dataUpdateCount ?? 0) !==
              (before?.dataUpdateCount ?? 0) ||
            Boolean(current?.isInvalidated) !== Boolean(before?.isInvalidated)
          );
        });
      const refreshKeys = relatedProjectionKeys(
        selectedRouterToRefresh,
        ownerId,
        publishActive,
      );
      const selectionChanged = () => {
        if (!publishActive) return false;
        const currentProviderId = queryClient.getQueryData(
          codexCurrentProviderKey,
        );
        return (
          codexSelectionRevisions.get(queryClient) !==
            previousSelectionRevision ||
          (previousProviderId !== undefined &&
            currentProviderId !== undefined &&
            currentProviderId !== previousProviderId) ||
          (previousProviderId === undefined &&
            Boolean(
              currentProviderId && ownerId && currentProviderId !== ownerId,
            ))
        );
      };
      const invalidatedProjectionKeys = [
        ...queries.map(({ key }) => key),
        ...refreshKeys,
      ];
      const ignoreSupersededSelection = async () => {
        // The switch already refreshed projections. A result for the new
        // owner may also describe a write after that read, so check it again.
        if (
          !publishActive ||
          !ownerId ||
          ownerId === queryClient.getQueryData(codexCurrentProviderKey)
        ) {
          await invalidateQueriesAfterWrite(
            queryClient,
            invalidatedProjectionKeys,
          );
        }
      };

      if (codexProviderSwitchReads.has(queryClient)) {
        await waitForCodexProviderSwitchRead(queryClient);
      }
      if (selectionChanged()) return ignoreSupersededSelection();
      if (!cacheChanged()) {
        await Promise.all(
          queries.map(({ key }) =>
            queryClient.cancelQueries({ queryKey: key, exact: true }),
          ),
        );
      }
      if (codexProviderSwitchReads.has(queryClient)) {
        await waitForCodexProviderSwitchRead(queryClient);
      }
      if (selectionChanged()) return ignoreSupersededSelection();
      if (cacheChanged()) {
        // A newer read or write may already describe a later projection.
        await invalidateQueriesAfterWrite(
          queryClient,
          invalidatedProjectionKeys,
        );
        return;
      }
      if (publishActive) queryClient.setQueryData(projectionKey, status);
      if (ownerKey) queryClient.setQueryData(ownerKey, status);
      await invalidateQueriesAfterWrite(queryClient, refreshKeys);
    },
    async invalidateActiveProjection(selectedRouterId?: string) {
      await invalidateQueriesAfterWrite(queryClient, [
        projectionKey,
        ...relatedProjectionKeys(selectedRouterId),
      ]);
    },
  };
}

/**
 * Reconcile projection caches published by a Codex provider write.
 *
 * Provider-set commits return the projection statuses they generated. Applying
 * those statuses through the same race-aware capture path used by orchestration
 * saves keeps the active and per-router projections owned by one cache boundary.
 * A write that did not publish a status still invalidates the active projection
 * so a later read can recover it.
 */
export async function reconcileCodexProjectionCaches(
  queryClient: QueryClient,
  projections: readonly CodexRoutingProjectionStatus[] = [],
): Promise<void> {
  const projectionQueries = captureCodexProjectionQueries(queryClient);
  if (projections.length === 0) {
    await projectionQueries.invalidateActiveProjection();
    return;
  }

  const cachedActiveProjection = queryClient.getQueryData(
    orchestrationProjectionQuery.queryKey,
  );
  const selectedProviderId = queryClient.getQueryData(codexCurrentProviderKey);
  const activeProviderId =
    selectedProviderId ??
    (projections.length === 1
      ? projections[0].routerProviderId
      : cachedActiveProjection?.routerProviderId);
  let activeProjection: CodexRoutingProjectionStatus | null = null;
  for (const projection of projections) {
    if (projection.routerProviderId === activeProviderId) {
      activeProjection = projection;
      continue;
    }
    await projectionQueries.applyActiveProjection(
      projection,
      projection.routerProviderId,
      { publishActive: false },
    );
  }
  if (activeProjection) {
    await projectionQueries.applyActiveProjection(
      activeProjection,
      activeProjection.routerProviderId,
    );
  } else {
    await projectionQueries.invalidateActiveProjection();
  }
}

export function refreshCodexProviderInventoryViews(
  queryClient: QueryClient,
): Promise<void> {
  return invalidateQueriesAfterWrite(queryClient, [
    ["providers", "codex"],
    ["codex-provider-adaptation-summaries"],
  ]);
}

/** Refresh the canonical Codex provider views after a provider-set write. */
export async function refreshCodexProviderWriteViews(
  queryClient: QueryClient,
  projections: readonly CodexRoutingProjectionStatus[] = [],
): Promise<void> {
  await refreshCodexProviderInventoryViews(queryClient);
  await reconcileCodexProjectionCaches(queryClient, projections);
}

export function captureOrchestrationQueries(queryClient: QueryClient) {
  const settingsKey = orchestrationSettingsQuery.queryKey;
  const previousSettings = queryClient.getQueryState(settingsKey);
  const projection = captureCodexProjectionQueries(queryClient);
  return {
    ...projection,
    async applySave(result: OrchestrationSaveResult) {
      // A concurrent read or write may already describe a later SQLite state.
      if (
        (previousSettings && previousSettings.fetchStatus !== "idle") ||
        previousSettings !== queryClient.getQueryState(settingsKey)
      ) {
        await invalidateQueriesAfterWrite(queryClient, [settingsKey]);
      } else {
        queryClient.setQueryData(settingsKey, result.settings);
      }
      if (result.publicationError)
        await projection.invalidateActiveProjection();
      else await projection.applyActiveProjection(result.codexProjection);
    },
  };
}
