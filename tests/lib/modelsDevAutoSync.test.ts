import { beforeEach, describe, expect, it, vi } from "vitest";

const {
  getModelsDevSyncConfig,
  updateModelPricingBatch,
  recordModelsDevSyncResult,
} = vi.hoisted(() => ({
  getModelsDevSyncConfig: vi.fn(),
  updateModelPricingBatch: vi.fn(),
  recordModelsDevSyncResult: vi.fn(),
}));

vi.mock("@/lib/api/usage", () => ({
  usageApi: {
    getModelsDevSyncConfig,
    updateModelPricingBatch,
    recordModelsDevSyncResult,
  },
}));

import {
  MODELS_DEV_STARTUP_SYNC_INTERVAL_MS,
  MODELS_DEV_SYNC_RETRY_INTERVAL_MS,
  startModelsDevPricingAutoSync,
  syncModelsDevPricing,
  syncModelsDevPricingOnStartup,
} from "@/lib/modelsDevAutoSync";

const state = {
  configPath: "C:/Users/test/.cc-switch/model-pricing.json",
  config: {
    autoSyncEnabled: true,
    includeCommonModels: true,
    selectedModelKeys: ["relay/custom-model"],
    excludedCommonModelKeys: [],
    lastSyncAt: null,
    lastSyncError: null,
  },
};

describe("syncModelsDevPricing", () => {
  beforeEach(() => {
    vi.useRealTimers();
    vi.clearAllMocks();
    updateModelPricingBatch.mockResolvedValue(2);
    recordModelsDevSyncResult.mockResolvedValue(undefined);
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({
          openai: {
            models: {
              "gpt-5": {
                name: "GPT-5",
                release_date: "2025-08-01",
                cost: { input: 1, output: 2 },
              },
            },
          },
          relay: {
            models: {
              "custom-model": {
                name: "Custom Model",
                release_date: "2025-07-01",
                cost: { input: 0.5, output: 1 },
              },
            },
          },
        }),
      }),
    );
  });

  it("coalesces focus catchup and retries a failed periodic refresh", async () => {
    vi.useFakeTimers();
    getModelsDevSyncConfig.mockResolvedValue(state);
    const response = {
      ok: true,
      json: async () => ({
        relay: {
          models: {
            "custom-model": {
              name: "Custom Model",
              cost: { input: 0.5, output: 1 },
            },
          },
        },
      }),
    } as Response;
    let release!: (response: Response) => void;
    vi.mocked(fetch).mockImplementationOnce(
      () => new Promise<Response>((resolve) => (release = resolve)),
    );
    const stop = startModelsDevPricingAutoSync();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));
    window.dispatchEvent(new Event("focus"));
    window.dispatchEvent(new Event("focus"));
    expect(fetch).toHaveBeenCalledTimes(1);
    release(response);
    await vi.advanceTimersByTimeAsync(0);
    expect(fetch).toHaveBeenCalledTimes(1);
    stop();

    getModelsDevSyncConfig.mockResolvedValue({
      ...state,
      config: { ...state.config, lastSyncAt: null },
    });
    vi.mocked(fetch).mockRejectedValueOnce(new Error("offline"));
    const retryStop = startModelsDevPricingAutoSync();
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(MODELS_DEV_SYNC_RETRY_INTERVAL_MS);
    retryStop();
    expect(fetch).toHaveBeenCalledTimes(3);
    vi.useRealTimers();
    expect(MODELS_DEV_SYNC_RETRY_INTERVAL_MS).toBe(15 * 60 * 1000);
    expect(MODELS_DEV_STARTUP_SYNC_INTERVAL_MS).toBe(6 * 60 * 60 * 1000);
  });

  it("skips network access when automatic sync is disabled", async () => {
    getModelsDevSyncConfig.mockResolvedValue({
      ...state,
      config: { ...state.config, autoSyncEnabled: false },
    });

    const result = await syncModelsDevPricing();

    expect(result.skipped).toBe(true);
    expect(fetch).not.toHaveBeenCalled();
    expect(updateModelPricingBatch).not.toHaveBeenCalled();
  });

  it("skips startup network access when pricing synced within the interval", async () => {
    // Keep a meaningful margin inside the interval. A 1 ms margin races the
    // async mocked config lookup and makes this test depend on machine load.
    const lastSyncAt =
      Date.now() - MODELS_DEV_STARTUP_SYNC_INTERVAL_MS + 60_000;
    getModelsDevSyncConfig.mockResolvedValue({
      ...state,
      config: { ...state.config, lastSyncAt },
    });

    const result = await syncModelsDevPricing();

    expect(result).toEqual({
      skipped: true,
      selected: 0,
      imported: 0,
      changed: 0,
      syncedAt: lastSyncAt,
    });
    expect(fetch).not.toHaveBeenCalled();
    expect(updateModelPricingBatch).not.toHaveBeenCalled();
  });

  it("imports common and explicitly selected models in one batch", async () => {
    getModelsDevSyncConfig.mockResolvedValue(state);

    const result = await syncModelsDevPricing();

    expect(updateModelPricingBatch).toHaveBeenCalledTimes(1);
    expect(updateModelPricingBatch).toHaveBeenCalledWith([
      expect.objectContaining({ modelId: "gpt-5", inputCostPerMillion: "1" }),
      expect.objectContaining({
        modelId: "custom-model",
        inputCostPerMillion: "0.5",
      }),
    ]);
    expect(result).toMatchObject({
      skipped: false,
      selected: 2,
      imported: 2,
      changed: 2,
    });
    expect(recordModelsDevSyncResult).toHaveBeenCalledWith(
      expect.any(Number),
      null,
    );
    const fetchOptions = vi.mocked(fetch).mock.calls[0]?.[1];
    expect(fetchOptions).toEqual({ signal: expect.any(AbortSignal) });
    expect(fetchOptions).not.toHaveProperty("cache");
  });

  it("stops a startup sync when automatic sync is disabled during download", async () => {
    getModelsDevSyncConfig.mockResolvedValueOnce(state).mockResolvedValueOnce({
      ...state,
      config: { ...state.config, autoSyncEnabled: false, lastSyncAt: 123 },
    });

    const result = await syncModelsDevPricing();

    expect(result).toEqual({
      skipped: true,
      selected: 0,
      imported: 0,
      changed: 0,
      syncedAt: 123,
    });
    expect(updateModelPricingBatch).not.toHaveBeenCalled();
    expect(recordModelsDevSyncResult).not.toHaveBeenCalled();
  });

  it("uses the latest model selection after the download completes", async () => {
    getModelsDevSyncConfig.mockResolvedValueOnce(state).mockResolvedValueOnce({
      ...state,
      config: {
        ...state.config,
        includeCommonModels: false,
        selectedModelKeys: ["relay/custom-model"],
      },
    });

    await syncModelsDevPricing();

    expect(updateModelPricingBatch).toHaveBeenCalledWith([
      expect.objectContaining({ modelId: "custom-model" }),
    ]);
  });

  it("uses the latest selection for a forced sync even when automatic sync is disabled", async () => {
    getModelsDevSyncConfig.mockResolvedValueOnce({
      ...state,
      config: {
        ...state.config,
        autoSyncEnabled: false,
        includeCommonModels: false,
        selectedModelKeys: ["relay/custom-model"],
        lastSyncAt: Date.now(),
      },
    });

    const result = await syncModelsDevPricing(state, true);

    expect(result.skipped).toBe(false);
    expect(updateModelPricingBatch).toHaveBeenCalledWith([
      expect.objectContaining({ modelId: "custom-model" }),
    ]);
  });

  it("persists the last error without replacing the previous success time", async () => {
    const previous = { ...state, config: { ...state.config, lastSyncAt: 123 } };
    getModelsDevSyncConfig.mockResolvedValue(previous);
    vi.mocked(fetch).mockRejectedValueOnce(new Error("offline"));

    await expect(syncModelsDevPricing()).rejects.toThrow("offline");
    expect(recordModelsDevSyncResult).toHaveBeenCalledWith(null, "offline");
  });

  it("shares one active fetch between startup and a manual force sync", async () => {
    getModelsDevSyncConfig.mockResolvedValue(state);

    const response = {
      ok: true,
      json: async () => ({
        relay: {
          models: {
            "custom-model": {
              name: "Custom Model",
              release_date: "2025-07-01",
              cost: { input: 0.5, output: 1 },
            },
          },
        },
      }),
    } as Response;
    let releaseFetch!: () => void;
    vi.mocked(fetch).mockImplementationOnce(
      () =>
        new Promise<Response>((resolve) => {
          releaseFetch = () => resolve(response);
        }),
    );

    const startupPromise = syncModelsDevPricingOnStartup();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));

    const manualPromise = syncModelsDevPricing(state, true);
    const secondManualPromise = syncModelsDevPricing(state, true);
    expect(secondManualPromise).toBe(manualPromise);
    expect(fetch).toHaveBeenCalledTimes(1);
    releaseFetch();

    await expect(
      Promise.all([startupPromise, manualPromise, secondManualPromise]),
    ).resolves.toHaveLength(3);
    expect(updateModelPricingBatch).toHaveBeenCalledTimes(1);
    expect(recordModelsDevSyncResult).toHaveBeenCalledTimes(1);
  });
  it("coalesces forced follow-ups after an automatic attempt skips", async () => {
    const disabledState = {
      ...state,
      config: { ...state.config, autoSyncEnabled: false },
    };

    const automaticPromise = syncModelsDevPricing(disabledState);
    const firstForcePromise = syncModelsDevPricing(disabledState, true);
    const secondForcePromise = syncModelsDevPricing(disabledState, true);

    expect(secondForcePromise).toBe(firstForcePromise);
    await expect(automaticPromise).resolves.toMatchObject({ skipped: true });
    await expect(firstForcePromise).resolves.toMatchObject({ skipped: false });
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(updateModelPricingBatch).toHaveBeenCalledTimes(1);
  });

  it("starts one forced follow-up after an automatic attempt fails", async () => {
    const response = {
      ok: true,
      json: async () => ({
        relay: {
          models: {
            "custom-model": {
              name: "Custom Model",
              release_date: "2025-07-01",
              cost: { input: 0.5, output: 1 },
            },
          },
        },
      }),
    } as Response;
    vi.mocked(fetch)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce(response);

    const automaticPromise = syncModelsDevPricing(state);
    const firstForcePromise = syncModelsDevPricing(state, true);
    const secondForcePromise = syncModelsDevPricing(state, true);

    expect(secondForcePromise).toBe(firstForcePromise);
    await expect(automaticPromise).rejects.toThrow("offline");
    await expect(firstForcePromise).resolves.toMatchObject({ skipped: false });
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(updateModelPricingBatch).toHaveBeenCalledTimes(1);
  });
});
