import type {
  CodexApiKeyGroup,
  CodexApiKeyGroupMode,
  CodexCatalogModel,
} from "@/types";
import {
  CODEX_API_KEY_GROUP_ALIAS_MARKER,
  LEGACY_CODEX_API_KEY_GROUP_ALIAS_MARKER,
  codexApiKeyGroupAliasBase,
  codexApiKeyGroupId,
  codexApiKeyGroupMatch,
  codexApiKeyGroupUpstreamModel,
  isGeneratedCodexApiKeyGroupModel,
} from "@/lib/codexApiKeyGroup";

const modelKey = (model: string) => model.trim().toLowerCase();
const aliasSegment = (value: string) =>
  value
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "");

export function baseCodexCatalogModels(models: CodexCatalogModel[]) {
  return models.filter((model) => !isGeneratedCodexApiKeyGroupModel(model));
}

export function buildCodexApiKeyGroupCatalog(
  models: CodexCatalogModel[],
  groups: CodexApiKeyGroup[],
  mode: CodexApiKeyGroupMode,
  providerName: string,
) {
  const baseModels = baseCodexCatalogModels(models);
  if (mode !== "isolated") return baseModels;

  const previousAliases = new Map<string, string>();
  const bindingKey = (model: string, groupId: string) =>
    JSON.stringify([modelKey(model), groupId]);
  for (const { model, ...row } of models) {
    const base = codexApiKeyGroupAliasBase(model);
    if (!base) continue;
    const groupId =
      codexApiKeyGroupId({ model, ...row }) ??
      (modelKey(model).startsWith(
        `${modelKey(base)}${LEGACY_CODEX_API_KEY_GROUP_ALIAS_MARKER}`,
      )
        ? model
            .trim()
            .slice(
              base.trim().length +
                LEGACY_CODEX_API_KEY_GROUP_ALIAS_MARKER.length,
            )
        : undefined);
    const key = groupId ? bindingKey(base, groupId) : undefined;
    if (key && !previousAliases.has(key))
      previousAliases.set(key, model.trim());
  }

  const used = new Set(baseModels.map((row) => modelKey(row.model)));
  const provider = aliasSegment(providerName) || "provider";
  const bindings = [];
  for (const group of groups) {
    const groupId = group.id.trim();
    if (
      !groupId ||
      group.enabled === false ||
      !group.apiKeys.some((key) => key.trim())
    )
      continue;
    for (const base of baseModels) {
      const upstreamModel = codexApiKeyGroupUpstreamModel(base);
      if (!codexApiKeyGroupMatch(group, upstreamModel)) continue;
      const key = bindingKey(base.model, groupId);
      const prior = previousAliases.get(key);
      previousAliases.delete(key);
      const saved = prior && !used.has(modelKey(prior)) ? prior : undefined;
      if (saved) used.add(modelKey(saved));
      bindings.push({ base, group, groupId, upstreamModel, saved });
    }
  }

  return [
    ...baseModels,
    ...bindings.map(({ base, group, groupId, upstreamModel, saved }) => {
      let alias = saved;
      if (!alias) {
        const stem = `${base.model.trim()}${CODEX_API_KEY_GROUP_ALIAS_MARKER}${provider}-${aliasSegment(groupId) || "group"}`;
        alias = stem;
        for (let suffix = 2; used.has(modelKey(alias)); suffix++)
          alias = `${stem}-${suffix}`;
        used.add(modelKey(alias));
      }
      const label = group.label?.trim() || groupId;
      const { id: _baseId, ...catalogFields } = base as CodexCatalogModel & {
        id?: string;
      };
      return {
        ...catalogFields,
        model: alias,
        upstreamModel,
        displayName: `${base.displayName?.trim() || base.model.trim()} [${label}]`,
        apiKeyGroupId: groupId,
        apiKeyGroupGenerated: true,
        sortIndex: undefined,
      };
    }),
  ];
}
