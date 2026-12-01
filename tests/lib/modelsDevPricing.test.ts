import { beforeEach, describe, expect, it, vi } from "vitest";
import { fetchModelsDevPricing } from "@/lib/modelsDevPricing";

describe("fetchModelsDevPricing", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("shares one in-flight catalog download across consumers", async () => {
    const response = {
      ok: true,
      json: async () => ({
        openai: {
          models: {
            "gpt-5": { cost: { input: 1, output: 2 } },
          },
        },
      }),
    } as Response;
    let release!: () => void;
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          release = () => resolve(response);
        }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const first = fetchModelsDevPricing();
    const second = fetchModelsDevPricing();
    expect(second).toBe(first);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    release();
    await expect(Promise.all([first, second])).resolves.toHaveLength(2);
  });

  it("clears a failed in-flight request so a later caller can retry", async () => {
    const fetchMock = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce({
        ok: true,
        json: async () => ({}),
      } as Response);
    vi.stubGlobal("fetch", fetchMock);

    await expect(fetchModelsDevPricing()).rejects.toThrow("offline");
    await expect(fetchModelsDevPricing()).resolves.toEqual({});
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });
});
