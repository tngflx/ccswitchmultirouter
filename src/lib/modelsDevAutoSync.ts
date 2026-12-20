import { usageApi } from "@/lib/api/usage";
import {
  fetchModelsDevPricing,
  flattenModels,
  resolveModelsDevSelection,
  toModelPricing,
} from "@/lib/modelsDevPricing";
import type { ModelsDevSyncState } from "@/types/usage";

export interface ModelsDevSyncResult {
  skipped: boolean;
  selected: number;
  imported: number;
  changed: number;
  syncedAt: number | null;
}

export const MODELS_DEV_SYNC_CONFIG_QUERY_KEY = [
  "models-dev-sync-config",
] as const;
export const MODELS_DEV_STARTUP_SYNC_INTERVAL_MS = 6 * 60 * 60 * 1000;
export const MODELS_DEV_SYNC_RETRY_INTERVAL_MS = 15 * 60 * 1000;

const errorMessage = (error: unknown) =>
  error instanceof Error ? error.message : String(error);

async function performModelsDevPricingSync(
  state?: ModelsDevSyncState,
  force = false,
): Promise<ModelsDevSyncResult> {
  const initialState = state ?? (await usageApi.getModelsDevSyncConfig());
  const recentlySynced =
    initialState.config.lastSyncAt !== null &&
    Date.now() - initialState.config.lastSyncAt <
      MODELS_DEV_STARTUP_SYNC_INTERVAL_MS;
  if (!force && (!initialState.config.autoSyncEnabled || recentlySynced)) {
    return {
      skipped: true,
      selected: 0,
      imported: 0,
      changed: 0,
      syncedAt: initialState.config.lastSyncAt,
    };
  }

  try {
    const data = await fetchModelsDevPricing();
    const latestState = await usageApi.getModelsDevSyncConfig();
    if (!force && !latestState.config.autoSyncEnabled) {
      return {
        skipped: true,
        selected: 0,
        imported: 0,
        changed: 0,
        syncedAt: latestState.config.lastSyncAt,
      };
    }
    const entries = flattenModels(data);
    const activeModelIds =
      typeof usageApi.getActivePricingModelIds === "function"
        ? await usageApi.getActivePricingModelIds().catch(() => [])
        : [];
    const selectedEntries = resolveModelsDevSelection(
      entries,
      latestState.config,
      Array.isArray(activeModelIds) ? activeModelIds : [],
    );
    const pricing = toModelPricing(selectedEntries, Date.now());
    const changed = pricing.length
      ? await usageApi.updateModelPricingBatch(pricing)
      : 0;
    const syncedAt = Date.now();
    await usageApi.recordModelsDevSyncResult(syncedAt, null);
    return {
      skipped: false,
      selected: selectedEntries.length,
      imported: pricing.length,
      changed,
      syncedAt,
    };
  } catch (error) {
    try {
      await usageApi.recordModelsDevSyncResult(null, errorMessage(error));
    } catch (saveError) {
      console.warn(
        "[models.dev] Failed to persist automatic sync error",
        saveError,
      );
    }
    throw error;
  }
}

let syncInFlight: Promise<ModelsDevSyncResult> | null = null;
let syncInFlightIsForced = false;
let queuedForceSync: Promise<ModelsDevSyncResult> | null = null;

function startModelsDevPricingSync(
  state?: ModelsDevSyncState,
  force = false,
): Promise<ModelsDevSyncResult> {
  const promise = performModelsDevPricingSync(state, force);
  syncInFlight = promise;
  syncInFlightIsForced = force;
  void promise.then(
    () => {
      if (syncInFlight === promise) {
        syncInFlight = null;
        syncInFlightIsForced = false;
      }
    },
    () => {
      if (syncInFlight === promise) {
        syncInFlight = null;
        syncInFlightIsForced = false;
      }
    },
  );
  return promise;
}

/**
 * Share one active sync across startup and manual callers. A manual force
 * request joins active work. If the active startup attempt skips or fails,
 * callers share one forced follow-up instead of starting several retries.
 */
export function syncModelsDevPricing(
  state?: ModelsDevSyncState,
  force = false,
): Promise<ModelsDevSyncResult> {
  const active = syncInFlight;
  if (!active) return startModelsDevPricingSync(state, force);
  if (!force || syncInFlightIsForced) return active;
  if (queuedForceSync) return queuedForceSync;

  const queued = active.then(
    (result) =>
      result.skipped ? startModelsDevPricingSync(state, true) : result,
    () => startModelsDevPricingSync(state, true),
  );
  queuedForceSync = queued;
  void queued.then(
    () => {
      if (queuedForceSync === queued) queuedForceSync = null;
    },
    () => {
      if (queuedForceSync === queued) queuedForceSync = null;
    },
  );
  return queued;
}

let startupSync: Promise<ModelsDevSyncResult> | null = null;

/** Run once per renderer and at most once per interval across WebView rebuilds. */
export function syncModelsDevPricingOnStartup(): Promise<ModelsDevSyncResult> {
  startupSync ??= syncModelsDevPricing();
  return startupSync;
}

/**
 * Keep automatic pricing current while the renderer remains open. Focus and
 * online events share the same TTL check, so repeated events do not download
 * the catalog. A failed attempt gets one bounded retry window and still uses
 * the normal in-flight coalescing.
 */
export function startModelsDevPricingAutoSync(
  onSuccess?: (result: ModelsDevSyncResult) => void | Promise<void>,
  onError?: (error: unknown) => void | Promise<void>,
): () => void {
  let stopped = false;
  let timer: number | null = null;
  let observedSync: Promise<ModelsDevSyncResult> | null = null;

  const run = () => {
    if (stopped) return;
    const activeSync = syncModelsDevPricing();
    if (activeSync === observedSync) return;
    observedSync = activeSync;
    void activeSync
      .then((result) => {
        if (observedSync === activeSync) observedSync = null;
        if (stopped) return;
        if (!result.skipped) {
          void Promise.resolve(onSuccess?.(result)).catch((error) =>
            console.warn("[models.dev] Refresh callback failed", error),
          );
        }
        schedule(MODELS_DEV_STARTUP_SYNC_INTERVAL_MS);
      })
      .catch((error) => {
        if (observedSync === activeSync) observedSync = null;
        void Promise.resolve(onError?.(error)).catch((callbackError) =>
          console.warn("[models.dev] Error callback failed", callbackError),
        );
        if (!stopped) schedule(MODELS_DEV_SYNC_RETRY_INTERVAL_MS);
      });
  };

  const schedule = (delay: number) => {
    if (stopped) return;
    if (timer !== null) window.clearTimeout(timer);
    timer = window.setTimeout(() => {
      timer = null;
      run();
    }, delay);
  };

  const catchup = () => {
    if (stopped) return;
    run();
  };

  window.addEventListener("online", catchup);
  window.addEventListener("focus", catchup);
  run();

  return () => {
    stopped = true;
    if (timer !== null) window.clearTimeout(timer);
    window.removeEventListener("online", catchup);
    window.removeEventListener("focus", catchup);
  };
}
