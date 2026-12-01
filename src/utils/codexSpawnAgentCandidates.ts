import type { CodexCatalogModel, Provider } from "@/types";
import { readCodexCatalogSettings } from "@/lib/codexCatalogSchema";
import {
  buildCodexModelReferenceIndex,
  canonicalizeCodexModelReferences,
  type CodexModelReferenceIndex,
} from "@/lib/codexConfigSanitizer";

export type { CodexCatalogModel } from "@/types";

export interface CodexModelCatalog {
  models: CodexCatalogModel[];
  spawnAgentModels: string[];
}

export interface SpawnAgentCandidateValidation {
  visibleModels: string[];
  missingSelectedModels: string[];
  missingPriorityModels: string[];
  tooManySelected: boolean;
}

export const CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT = 5;
export const CODEX_SPAWN_AGENT_PRIORITY_MODELS = [
  "qwen3.6",
  "deepseek-v4-flash",
  "deepseek-v4-pro",
];

function prioritizeSpawnAgentModels(
  selectedModels: unknown[],
  catalogModels: CodexCatalogModel[],
  index: CodexModelReferenceIndex,
  limit: number,
): string[] {
  return canonicalizeCodexModelReferences(
    [...selectedModels, ...catalogModels.map(({ model }) => model)],
    index,
    limit,
  );
}

// 规整 spawn_agent 候选顺序：先保留已配置且仍存在的模型，再用 catalog 顺序补满前五个。
export function normalizeCodexSpawnAgentModels(
  selectedModels: string[],
  catalogModels: CodexCatalogModel[],
  limit = CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT,
): string[] {
  return prioritizeSpawnAgentModels(
    selectedModels,
    catalogModels,
    buildCodexModelReferenceIndex(catalogModels),
    limit,
  );
}

function readCandidateCatalog(
  provider: Pick<Provider, "settingsConfig"> | null,
  includedOnly: boolean,
): CodexModelCatalog {
  const catalog = readCodexCatalogSettings(provider?.settingsConfig);
  if (!catalog) {
    return { models: [], spawnAgentModels: [] };
  }

  const rawModels: unknown[] = Array.isArray(catalog.models)
    ? catalog.models
    : [];
  const models = rawModels
    .filter(
      (item: unknown): item is CodexCatalogModel =>
        !!item && typeof item === "object",
    )
    .filter((item) => typeof item.model === "string" && item.model.trim());
  const rawSpawnAgentModels: unknown[] = Array.isArray(catalog.spawnAgentModels)
    ? catalog.spawnAgentModels
    : Array.isArray(catalog.spawn_agent_models)
      ? catalog.spawn_agent_models
      : [];
  const index = buildCodexModelReferenceIndex(models);
  return {
    models: includedOnly
      ? models.filter(({ model }) => index.resolve(model))
      : models,
    spawnAgentModels: prioritizeSpawnAgentModels(
      rawSpawnAgentModels,
      models,
      index,
      CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT,
    ),
  };
}

// Editors retain the full inventory, including ambiguous or excluded rows.
export function readCodexModelCatalog(
  provider: Pick<Provider, "settingsConfig"> | null,
): CodexModelCatalog {
  return readCandidateCatalog(provider, false);
}

export function readIncludedCodexModelCatalog(
  provider: Pick<Provider, "settingsConfig"> | null,
): CodexModelCatalog {
  return readCandidateCatalog(provider, true);
}

// 展示模型名称时优先使用 catalog 的 displayName，保留 slug 方便用户复制。
export function catalogModelLabel(model: CodexCatalogModel): string {
  const id = model.model?.trim() ?? "";
  const displayName = model.displayName ?? model.display_name;
  return displayName?.trim() ? `${displayName.trim()} (${id})` : id;
}

// 将用户选择规整到当前 catalog 中真实存在的前五个模型。
export function normalizeSpawnAgentCandidateSelection(
  selectedModels: string[],
  catalogModels: CodexCatalogModel[],
  limit = CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT,
): string[] {
  return canonicalizeCodexModelReferences(
    selectedModels,
    buildCodexModelReferenceIndex(catalogModels),
    limit,
  );
}

// 拖动排序后的新顺序，同样保持在五个可见候选窗口内。
export function reorderSpawnAgentCandidates(
  selectedModels: string[],
  activeModel: string,
  overModel: string,
  limit = CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT,
): string[] {
  const activeIndex = selectedModels.indexOf(activeModel);
  const overIndex = selectedModels.indexOf(overModel);
  if (activeIndex < 0 || overIndex < 0 || activeIndex === overIndex) {
    return selectedModels.slice(0, limit);
  }

  const next = [...selectedModels];
  const [moved] = next.splice(activeIndex, 1);
  next.splice(overIndex, 0, moved);
  return next.slice(0, limit);
}

// 校验当前候选窗口是否覆盖用户选择和重点跨 provider 模型。
export function validateSpawnAgentCandidates(
  catalog: CodexModelCatalog,
  visibleModels: string[],
  priorityModels: string[] = [],
  limit = CODEX_SPAWN_AGENT_VISIBLE_MODEL_LIMIT,
): SpawnAgentCandidateValidation {
  const index = buildCodexModelReferenceIndex(catalog.models);
  const visible = visibleModels.slice(0, limit).filter(Boolean);
  const visibleSet = new Set(canonicalizeCodexModelReferences(visible, index));
  const selected = canonicalizeCodexModelReferences(
    catalog.spawnAgentModels,
    index,
  );

  return {
    visibleModels: visible,
    missingSelectedModels: selected.filter((model) => !visibleSet.has(model)),
    missingPriorityModels: canonicalizeCodexModelReferences(
      priorityModels,
      index,
    ).filter((model) => !visibleSet.has(model)),
    tooManySelected: catalog.spawnAgentModels.length > limit,
  };
}
