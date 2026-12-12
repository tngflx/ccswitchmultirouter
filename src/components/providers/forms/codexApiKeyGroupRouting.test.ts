import { describe, expect, it } from "vitest";
import {
  baseCodexCatalogModels,
  buildCodexApiKeyGroupCatalog,
} from "./codexApiKeyGroupRouting";
import { normalizeCodexApiKeyGroupMode } from "@/lib/codexApiKeyGroup";

const catalog = [{ model: "gpt-5.6-sol", upstreamModel: "gpt-5.6-sol" }];

describe("Codex API key group routing", () => {
  it("normalizes the persisted mode", () => {
    expect(normalizeCodexApiKeyGroupMode(undefined)).toBe("isolated");
    expect(normalizeCodexApiKeyGroupMode("round_robin")).toBe("round_robin");
  });

  it("projects isolated aliases and removes stale projections", () => {
    const group = { id: "astra", apiKeys: ["key"], models: ["gpt-5.6-sol"] };
    const projected = buildCodexApiKeyGroupCatalog(
      catalog,
      [group],
      "isolated",
      "Sublyx",
    );
    expect(projected[1]).toMatchObject({
      model: "gpt-5.6-sol--codex-key-sublyx-astra",
      apiKeyGroupId: "astra",
      apiKeyGroupGenerated: true,
    });
    expect(baseCodexCatalogModels(projected)).toEqual(catalog);
  });

  it("replaces legacy marker-only projections with the current group rows", () => {
    const legacyCatalog = [
      ...catalog,
      { ...catalog[0], model: "gpt-5.6-sol--CCG-legacy" },
    ];
    const before = structuredClone(legacyCatalog);
    const group = { id: "astra", apiKeys: ["key"], models: ["gpt-5.6-sol"] };

    const projected = buildCodexApiKeyGroupCatalog(
      legacyCatalog,
      [group],
      "isolated",
      "Sublyx",
    );

    expect(projected.map((model) => model.model)).toEqual([
      "gpt-5.6-sol",
      "gpt-5.6-sol--codex-key-sublyx-astra",
    ]);
    expect(baseCodexCatalogModels(legacyCatalog)).toEqual(catalog);
    expect(legacyCatalog).toEqual(before);
  });

  it("does not project aliases for pooled mode or disabled groups", () => {
    const group = { id: "astra", apiKeys: ["key"], models: ["gpt-5.6-sol"] };
    expect(
      buildCodexApiKeyGroupCatalog(catalog, [group], "round_robin", "Sublyx"),
    ).toEqual(catalog);
    expect(
      buildCodexApiKeyGroupCatalog(
        catalog,
        [{ ...group, enabled: false }],
        "isolated",
        "Sublyx",
      ),
    ).toEqual(catalog);
  });

  it("keeps saved alias IDs when the provider or group label is renamed", () => {
    const groups = [
      { id: "astra", apiKeys: ["fixture"], models: ["gpt-5.6-sol"] },
      { id: "nova", apiKeys: ["fixture"], models: ["gpt-5.6-sol"] },
    ];
    const previous = [
      ...catalog,
      { ...catalog[0], model: "gpt-5.6-sol--ccg-astra" },
      {
        ...catalog[0],
        model: "gpt-5.6-sol--codex-key-sublyx-nova",
        apiKeyGroupId: "nova",
      },
    ];
    const projected = buildCodexApiKeyGroupCatalog(
      previous,
      groups,
      "isolated",
      "New Name",
    );
    expect(projected.map(({ model }) => model)).toEqual(
      previous.map(({ model }) => model),
    );
    expect(
      projected.slice(1).map(({ apiKeyGroupId }) => apiKeyGroupId),
    ).toEqual(["astra", "nova"]);
  });

  it("gives overlapping group slugs separate names without copying the base ID", () => {
    const base = { ...catalog[0], id: "upstream-id" };
    const groups = ["A B", "A-B"].map((id) => ({
      id,
      apiKeys: ["fixture"],
      models: [base.model],
    }));
    const result = buildCodexApiKeyGroupCatalog(
      [base],
      groups,
      "isolated",
      "Sublyx Relay",
    );
    expect(
      result.slice(1).map(({ model, apiKeyGroupId }) => [model, apiKeyGroupId]),
    ).toEqual([
      ["gpt-5.6-sol--codex-key-sublyx-relay-a-b", "A B"],
      ["gpt-5.6-sol--codex-key-sublyx-relay-a-b-2", "A-B"],
    ]);
    expect(result[1]).not.toHaveProperty("id");
    expect(result[2]).not.toHaveProperty("id");
  });
});
