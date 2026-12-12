import type {
  CodexApiKeyGroup,
  CodexApiKeyGroupMode,
  CodexCatalogModel,
} from "@/types";

/**
 * Reserved suffix used for newly generated isolated API-key-group picker rows.
 *
 * The older `--ccg-` marker remains recognized below so saved catalogs and
 * route aliases continue to resolve during the marker migration.
 */
export const CODEX_API_KEY_GROUP_ALIAS_MARKER = "--codex-key-";
export const LEGACY_CODEX_API_KEY_GROUP_ALIAS_MARKER = "--ccg-";
const CODEX_API_KEY_GROUP_ALIAS_MARKERS = [
  CODEX_API_KEY_GROUP_ALIAS_MARKER,
  LEGACY_CODEX_API_KEY_GROUP_ALIAS_MARKER,
] as const;

export function codexApiKeyGroupAliasBase(model: string): string | undefined {
  const lower = model.toLowerCase();
  for (const marker of CODEX_API_KEY_GROUP_ALIAS_MARKERS) {
    const index = lower.indexOf(marker);
    if (index !== -1) return model.slice(0, index);
  }
  return undefined;
}

/**
 * Identify a generated credential-group catalog row across legacy and current
 * persisted shapes. Marker-only aliases remain generated when their optional
 * metadata is absent, so inherited base identities cannot leak into lookups.
 */
export function isGeneratedCodexApiKeyGroupModel(
  model: Pick<
    CodexCatalogModel,
    | "model"
    | "apiKeyGroupGenerated"
    | "api_key_group_generated"
    | "apiKeyGroupId"
    | "api_key_group_id"
  >,
): boolean {
  return (
    model.apiKeyGroupGenerated === true ||
    model.api_key_group_generated === true ||
    Boolean(model.apiKeyGroupId || model.api_key_group_id) ||
    codexApiKeyGroupAliasBase(model.model) !== undefined
  );
}

export function normalizeCodexApiKeyGroupMode(
  value: unknown,
): CodexApiKeyGroupMode {
  return typeof value === "string" && value.toLowerCase() === "round_robin"
    ? "round_robin"
    : "isolated";
}

export function readCodexApiKeyGroupMode(
  settings: Record<string, unknown> | null | undefined,
): CodexApiKeyGroupMode {
  return normalizeCodexApiKeyGroupMode(
    settings?.codexApiKeyGroupMode ?? settings?.codex_api_key_group_mode,
  );
}

export function readCodexApiKeyGroups(
  settings: Record<string, unknown> | null | undefined,
): CodexApiKeyGroup[] {
  const groups = settings?.codexApiKeyGroups ?? settings?.codex_api_key_groups;
  if (!Array.isArray(groups)) return [];
  const strings = (value: unknown) =>
    Array.isArray(value)
      ? value.filter((item): item is string => typeof item === "string")
      : [];
  return groups.flatMap((group) => {
    if (!group || typeof group.id !== "string") return [];
    return [
      {
        id: group.id.trim(),
        label: typeof group.label === "string" ? group.label : undefined,
        apiKeys: strings(group.apiKeys ?? group.api_keys),
        models: strings(group.models),
        prefixes: strings(group.prefixes),
        enabled: group.enabled !== false,
        strategy:
          group.strategy === "fixed" || group.strategy === "random"
            ? group.strategy
            : "round_robin",
      },
    ];
  });
}

export function codexApiKeyGroupId(
  model: CodexCatalogModel,
): string | undefined {
  return [model.apiKeyGroupId, model.api_key_group_id]
    .find((id) => typeof id === "string" && id.trim())
    ?.trim();
}

export function codexApiKeyGroupBinding(
  model: CodexCatalogModel,
): Pick<CodexCatalogModel, "apiKeyGroupId" | "apiKeyGroupGenerated"> {
  const groupId = codexApiKeyGroupId(model);
  return {
    ...(groupId ? { apiKeyGroupId: groupId } : {}),
    ...(isGeneratedCodexApiKeyGroupModel(model)
      ? { apiKeyGroupGenerated: true }
      : {}),
  };
}

export function codexApiKeyGroupUpstreamModel(
  model: CodexCatalogModel,
): string {
  return (
    model.upstreamModel?.trim() ||
    model.upstream_model?.trim() ||
    model.model.trim()
  );
}

export function codexApiKeyGroupMatch(
  group: CodexApiKeyGroup,
  model: string,
): number {
  const identity = model.trim().toLowerCase();
  if (!identity) return 0;
  if (
    (group.models ?? []).some((item) => item.trim().toLowerCase() === identity)
  ) {
    return Number.POSITIVE_INFINITY;
  }
  let longest = 0;
  for (const prefix of group.prefixes ?? []) {
    const candidate = prefix.trim().toLowerCase();
    if (identity.startsWith(candidate))
      longest = Math.max(longest, candidate.length);
  }
  return longest;
}

type CodexModelCredential = {
  kind: "provider" | "isolated" | "pool" | "unavailable";
  groups: string[];
};

/** Review the current catalog's effective credential paths without returning keys. */
export function summarizeCodexApiKeyGroups(
  models: CodexCatalogModel[],
  groups: CodexApiKeyGroup[],
  mode: CodexApiKeyGroupMode,
) {
  const groupSummaries = groups.map((group) => ({
    id: group.id.trim(),
    label: group.label?.trim() || group.id.trim(),
    enabled: group.enabled !== false,
    keyCount: group.apiKeys.filter((key) => key.trim()).length,
    modelCount: 0,
    strategy: group.strategy ?? "round_robin",
  }));
  const groupsById = new Map<string, (typeof groupSummaries)[number] | null>();
  for (const group of groupSummaries) {
    groupsById.set(group.id, groupsById.has(group.id) ? null : group);
  }
  const counts = { provider: 0, isolated: 0, pool: 0, unavailable: 0 };
  const rows = new Map<string, CodexModelCredential>();
  for (const model of models) {
    const publicId = model.model.trim().toLowerCase();
    if (!publicId || model.enabled === false) continue;
    const generated = isGeneratedCodexApiKeyGroupModel(model);
    let credential: CodexModelCredential = { kind: "provider", groups: [] };
    if (generated && mode === "isolated") {
      const group = groupsById.get(codexApiKeyGroupId(model) ?? "");
      credential =
        group?.enabled && group.keyCount
          ? { kind: "isolated", groups: [group.label] }
          : { kind: "unavailable", groups: [] };
    } else {
      const upstream = codexApiKeyGroupUpstreamModel(model);
      let strongest = 0;
      let matches: string[] = [];
      for (const [index, group] of groups.entries()) {
        const match = codexApiKeyGroupMatch(group, upstream);
        if (!match) continue;
        const summary = groupSummaries[index];
        if (!generated) summary.modelCount++;
        if (
          mode !== "round_robin" ||
          !summary.enabled ||
          !summary.keyCount ||
          match < strongest
        )
          continue;
        if (match > strongest) matches = [];
        strongest = match;
        matches.push(summary.label);
      }
      if (matches.length) credential = { kind: "pool", groups: matches };
    }
    rows.set(publicId, credential);
    counts[credential.kind]++;
  }
  return { rows, counts, groups: groupSummaries };
}
