import { describe, expect, it } from "vitest";
import {
  normalizeSpawnAgentCandidateSelection,
  readCodexModelCatalog,
  readIncludedCodexModelCatalog,
  reorderSpawnAgentCandidates,
  validateSpawnAgentCandidates,
  type CodexCatalogModel,
} from "@/utils/codexSpawnAgentCandidates";
import type { Provider } from "@/types";

const catalogModels: CodexCatalogModel[] = [
  { model: "gpt-5.4" },
  { model: "gpt-5.4-mini" },
  { model: "qwen3.6" },
  { model: "deepseek-v4-flash" },
  { model: "deepseek-v4-pro" },
  { model: "gpt-5.5" },
];

/// 构造只包含本测试关心字段的 Provider，避免测试依赖真实数据库或 Tauri 命令。
function providerWithModelCatalog(modelCatalog: unknown): Provider {
  return {
    id: "codex_model_router_v2",
    name: "Codex MultiRouter",
    settingsConfig: { modelCatalog },
  };
}

describe("codexSpawnAgentCandidates", () => {
  it("retains excluded inventory for editors but never offers it to model or agent pickers", () => {
    const provider = providerWithModelCatalog({
      models: [{ model: "kept" }, { model: "hidden", enabled: false }],
      spawnAgentModels: ["hidden", "kept"],
    });
    const raw = readCodexModelCatalog(provider);
    expect(raw.models).toHaveLength(2);
    expect(raw.spawnAgentModels).toEqual(["kept"]);
    expect(readIncludedCodexModelCatalog(provider).models).toEqual([
      { model: "kept" },
    ]);
    expect(
      normalizeSpawnAgentCandidateSelection(["hidden", "kept"], raw.models),
    ).toEqual(["kept"]);
    expect(
      validateSpawnAgentCandidates(
        { ...raw, spawnAgentModels: ["hidden", "kept"] },
        ["kept"],
        ["hidden"],
      ),
    ).toMatchObject({ missingSelectedModels: [], missingPriorityModels: [] });
  });

  it("keeps saved aliases in candidate order using the current public ID", () => {
    const models = [
      { model: "other" },
      { model: "current", aliases: ["previous"], upstreamModel: "wire" },
    ];
    const provider = providerWithModelCatalog({
      models,
      spawnAgentModels: [" Previous ", "wire", "other"],
    });

    expect(readCodexModelCatalog(provider).spawnAgentModels).toEqual([
      "current",
      "other",
    ]);
    expect(
      normalizeSpawnAgentCandidateSelection(
        ["previous", "wire", "current"],
        models,
      ),
    ).toEqual(["current"]);
  });

  it("checks the full inventory before exposing picker rows or candidates", () => {
    const models = [
      { model: "shared" },
      { model: "SHARED", enabled: false },
      { model: "disabled", enabled: false },
      { model: "available", aliases: ["shared", "disabled"] },
    ];
    const provider = providerWithModelCatalog({
      models,
      spawnAgentModels: ["shared", "disabled"],
    });

    expect(readCodexModelCatalog(provider).models).toEqual(models);
    expect(readIncludedCodexModelCatalog(provider)).toEqual({
      models: [models[3]],
      spawnAgentModels: ["available"],
    });
    expect(
      normalizeSpawnAgentCandidateSelection(["shared", "disabled"], models),
    ).toEqual([]);
  });

  it("compares selected and live candidates by canonical identity", () => {
    const result = validateSpawnAgentCandidates(
      {
        models: [{ model: "canonical", aliases: ["legacy"] }],
        spawnAgentModels: ["canonical"],
      },
      ["legacy"],
      ["legacy"],
    );

    expect(result).toMatchObject({
      visibleModels: ["legacy"],
      missingSelectedModels: [],
      missingPriorityModels: [],
    });
  });

  it("读取 camelCase 子 Agent 候选并限制为前五个", () => {
    const provider = providerWithModelCatalog({
      models: catalogModels,
      spawnAgentModels: [
        "qwen3.6",
        "deepseek-v4-flash",
        "deepseek-v4-pro",
        "gpt-5.4",
        "gpt-5.4-mini",
        "gpt-5.5",
      ],
    });

    const catalog = readCodexModelCatalog(provider);

    expect(catalog.models).toHaveLength(6);
    expect(catalog.spawnAgentModels).toEqual([
      "qwen3.6",
      "deepseek-v4-flash",
      "deepseek-v4-pro",
      "gpt-5.4",
      "gpt-5.4-mini",
    ]);
  });

  it("兼容 snake_case 子 Agent 候选字段", () => {
    const provider = providerWithModelCatalog({
      models: catalogModels,
      spawn_agent_models: ["deepseek-v4-flash", "qwen3.6"],
    });

    expect(readCodexModelCatalog(provider).spawnAgentModels).toEqual([
      "deepseek-v4-flash",
      "qwen3.6",
      "gpt-5.4",
      "gpt-5.4-mini",
      "deepseek-v4-pro",
    ]);
  });

  it("never revives models from a stale legacy catalog", () => {
    const provider = providerWithModelCatalog({
      models: [],
      model_catalog: {
        models: [{ model: "removed-model" }],
        spawnAgentModels: ["removed-model"],
      },
    });

    expect(readCodexModelCatalog(provider)).toEqual({
      models: [],
      spawnAgentModels: [],
    });
  });

  it("规整选择时去掉未知模型和重复模型", () => {
    expect(
      normalizeSpawnAgentCandidateSelection(
        ["qwen3.6", "missing-model", "qwen3.6", "deepseek-v4-flash"],
        catalogModels,
      ),
    ).toEqual(["qwen3.6", "deepseek-v4-flash"]);
  });

  it("拖拽排序后仍保持在可见数量上限内", () => {
    expect(
      reorderSpawnAgentCandidates(
        [
          "qwen3.6",
          "deepseek-v4-flash",
          "deepseek-v4-pro",
          "gpt-5.4",
          "gpt-5.4-mini",
        ],
        "deepseek-v4-pro",
        "qwen3.6",
      ),
    ).toEqual([
      "deepseek-v4-pro",
      "qwen3.6",
      "deepseek-v4-flash",
      "gpt-5.4",
      "gpt-5.4-mini",
    ]);
  });

  it("默认只校验用户已选候选，不强制未选择的重点模型进入前五", () => {
    const result = validateSpawnAgentCandidates(
      {
        models: catalogModels,
        spawnAgentModels: ["qwen3.6", "deepseek-v4-flash"],
      },
      ["gpt-5.4", "gpt-5.4-mini", "gpt-5.5"],
    );

    expect(result.missingSelectedModels).toEqual([
      "qwen3.6",
      "deepseek-v4-flash",
    ]);
    expect(result.missingPriorityModels).toEqual([]);
  });

  it("显式传入重点模型时仍可计算推荐模型缺口", () => {
    const result = validateSpawnAgentCandidates(
      {
        models: catalogModels,
        spawnAgentModels: ["qwen3.6", "deepseek-v4-flash"],
      },
      ["gpt-5.4", "gpt-5.4-mini", "gpt-5.5"],
      ["qwen3.6", "deepseek-v4-flash", "deepseek-v4-pro"],
    );

    expect(result.missingPriorityModels).toEqual([
      "qwen3.6",
      "deepseek-v4-flash",
      "deepseek-v4-pro",
    ]);
  });
});
