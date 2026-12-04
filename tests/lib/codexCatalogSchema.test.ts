import { describe, expect, it } from "vitest";
import {
  hasCodexCatalog,
  normalizeCodexCatalogSettings,
  parseCodexContextWindow,
  readCodexCatalogSettings,
} from "@/lib/codexCatalogSchema";

describe("Codex catalog schema helpers", () => {
  it("prefers the canonical catalog over a conflicting legacy alias", () => {
    const canonical = { models: [{ id: "canonical" }] };
    const settings = {
      modelCatalog: canonical,
      model_catalog: { models: [{ id: "legacy" }] },
    };

    expect(readCodexCatalogSettings(settings)).toBe(canonical);
    expect(hasCodexCatalog(settings)).toBe(true);
  });

  it("keeps an explicit canonical empty catalog authoritative", () => {
    const settings = {
      modelCatalog: { models: [] },
      model_catalog: { models: [{ id: "stale" }] },
    };

    expect(readCodexCatalogSettings(settings)).toEqual({ models: [] });
    expect(hasCodexCatalog(settings)).toBe(true);
  });

  it("falls back to the legacy alias only when canonical data is absent or malformed", () => {
    const legacy = { models: [{ id: "legacy" }] };

    expect(
      readCodexCatalogSettings({
        modelCatalog: { models: "invalid" },
        model_catalog: legacy,
      }),
    ).toBe(legacy);
    expect(readCodexCatalogSettings({ model_catalog: legacy })).toBe(legacy);
  });

  it("rejects settings when neither catalog has a valid models array", () => {
    const settings = {
      modelCatalog: { models: "invalid" },
      model_catalog: { entries: [] },
    };

    expect(readCodexCatalogSettings(settings)).toBeUndefined();
    expect(hasCodexCatalog(settings)).toBe(false);
  });

  it("normalizes legacy catalog keys and model capability aliases", () => {
    const normalized = normalizeCodexCatalogSettings({
      context_window: "2m",
      model_catalog: {
        display_name_style: "friendly",
        models: [
          {
            display_name: "Legacy Model",
            context_window: "128k",
            vision: true,
            reasoning: {
              supported_efforts: ["low", "high"],
              default_effort: "high",
              upstream: {
                format: "object",
                effort_map: { high: "high" },
              },
            },
            codex_cache: {
              cache_mode: "prompt",
            },
          },
        ],
      },
    });

    expect(normalized.model_catalog).toBeUndefined();
    expect(normalized.contextWindow).toBe(2000000);
    expect(normalized.modelCatalog).toEqual({
      displayNameStyle: "friendly",
      models: [
        {
          displayName: "Legacy Model",
          contextWindow: 128000,
          supportsImage: true,
          reasoning: {
            supportedEfforts: ["low", "high"],
            defaultEffort: "high",
            upstream: {
              format: "reasoning_object",
              effortMap: { high: "high" },
            },
            supportStatus: "unknown",
            controlKind: "graded",
            schemaVersion: 2,
            disableAllowed: false,
          },
          codexCache: {
            cacheMode: "prompt",
          },
        },
      ],
    });
  });

  it("preserves an explicit empty catalog during normalization", () => {
    const normalized = normalizeCodexCatalogSettings({
      modelCatalog: { models: [] },
      model_catalog: { models: [{ id: "stale" }] },
    });

    expect(normalized.modelCatalog).toEqual({ models: [] });
    expect(normalized.model_catalog).toBeUndefined();
  });

  describe("parseCodexContextWindow", () => {
    it.each([
      [128000, 128000],
      ["128000", 128000],
      ["128k", 128000],
      ["2m", 2000000],
      [" 256 K ", 256000],
    ])("parses %j as %j", (value, expected) => {
      expect(parseCodexContextWindow(value)).toBe(expected);
    });

    it.each([
      0,
      -1,
      1.5,
      "",
      "0",
      "-1",
      "1.5",
      "128,000 tokens",
      "9007199254740992",
    ])("rejects invalid context window %j", (value) => {
      expect(parseCodexContextWindow(value)).toBeUndefined();
    });
  });
});
