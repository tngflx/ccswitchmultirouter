import type {
  CodexCatalogModel,
  CodexModelReasoningCapability,
  CodexReasoningEffort,
} from "@/types";
import { normalizeCodexReasoning } from "@/lib/codexCatalogSchema";
import {
  indexExistingCodexContextModels,
  resolveFetchedCodexModelContextWindow,
} from "@/utils/codexModelContext";
import {
  modelBindingIdentityValues,
  modelIdentityValues,
  normalizeModelIdentityMetadata,
  type ModelIdentityShape,
} from "@/lib/modelIdentities";

export type CodexCatalogRowLike = CodexCatalogModel &
  ModelIdentityShape & { rowId?: string };
export type CodexCatalogRowSeed = Partial<CodexCatalogModel> &
  Record<string, unknown>;

export interface FetchedCodexCatalogModel extends ModelIdentityShape {
  id: string;
  upstreamModel?: string | null;
  displayName?: string | null;
  canonicalSlug?: string | null;
  slug?: string | null;
  name?: string | null;
  aliases?: string[] | Record<string, string> | null;
  contextWindow?: number | null;
  inputModalities?: string[] | null;
  supportsImage?: boolean | null;
  supportsParallelToolCalls?: boolean | null;
  protocolCapability?: CodexCatalogModel["protocolCapability"] | null;
  reasoning?: CodexCatalogModel["reasoning"] | null;
}

export interface CodexCatalogSyncSource {
  providerId?: string;
  providerName?: string;
  baseUrl?: string;
  websiteUrl?: string;
}

export interface CatalogSyncResult<T extends CodexCatalogRowLike> {
  rows: T[];
  added: number;
  hydrated: number;
  updated: string[];
  removed: number;
  removedModels: string[];
  removalSuppressed: boolean;
  missingRows: T[];
}

export type ExistingCatalogMetadataMode =
  "fill-missing" | "refresh" | "preserve";

export function catalogModelIdentity(value: unknown): string {
  return typeof value === "string" ? value.trim().toLowerCase() : "";
}

/** A single key's model list cannot describe a provider with independent key groups. */
export function isCompleteCodexCatalogFetch(apiKeyGroups: unknown): boolean {
  return (
    !Array.isArray(apiKeyGroups) ||
    !apiKeyGroups.some(
      (group) =>
        Array.isArray(group?.apiKeys) &&
        group.apiKeys.some(
          (key: unknown) => typeof key === "string" && key.trim(),
        ),
    )
  );
}

function nonEmptyString(value: unknown): string {
  return typeof value === "string" ? value.trim() : "";
}

// Catalogs and provider snapshots are plain JSON data. Compare the shared
// branches by identity and leave object property order out of the comparison.
export function jsonValuesEqual(
  left: unknown,
  right: unknown,
  ignoredProperty?: string,
): boolean {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right)) return false;
    if (left.length !== right.length) return false;
    for (let index = 0; index < left.length; index += 1) {
      if (
        !jsonValuesEqual(
          left[index] ?? null,
          right[index] ?? null,
          ignoredProperty,
        )
      ) {
        return false;
      }
    }
    return true;
  }
  if (
    left === null ||
    right === null ||
    typeof left !== "object" ||
    typeof right !== "object"
  ) {
    return false;
  }
  const leftRecord = left as Record<string, unknown>;
  const rightRecord = right as Record<string, unknown>;
  let propertyCount = 0;
  for (const key of Object.keys(leftRecord)) {
    if (key === ignoredProperty) continue;
    const value = leftRecord[key];
    if (value === undefined) continue;
    if (
      !Object.prototype.hasOwnProperty.call(rightRecord, key) ||
      !jsonValuesEqual(value, rightRecord[key], ignoredProperty)
    ) {
      return false;
    }
    propertyCount += 1;
  }
  for (const key of Object.keys(rightRecord)) {
    if (key !== ignoredProperty && rightRecord[key] !== undefined) {
      propertyCount -= 1;
    }
  }
  return propertyCount === 0;
}

function rowExplicitUpstreamModel(row: CodexCatalogRowLike): string {
  return (
    nonEmptyString(row.upstreamModel) || nonEmptyString(row.upstream_model)
  );
}

function rowIdentities(row: CodexCatalogRowLike): string[] {
  return modelBindingIdentityValues(row);
}

/** A family slug is display metadata, not evidence for a wire binding. */
function fetchedWireIdentities(model: ModelIdentityShape): string[] {
  return modelIdentityValues({
    id: model.id,
    upstreamModel: model.upstreamModel,
    upstream_model: model.upstream_model,
    aliases: model.aliases,
  });
}

function hasValue(value: unknown): boolean {
  return value !== undefined && value !== null && value !== "";
}

/** Explicit user declarations survive discovery and model rebinding. */
export function isExplicitCodexReasoningCapability(
  capability: CodexModelReasoningCapability | null | undefined,
): boolean {
  return Boolean(
    capability &&
    (capability.source === undefined ||
      capability.source === "user" ||
      capability.source === "user_confirmed_detection"),
  );
}

// Schema enum membership only, not a provider/model capability declaration.
// `none` disables reasoning and Ultra is a separate Codex orchestration overlay.
const nativeReasoningEfforts = {
  minimal: true,
  low: true,
  medium: true,
  high: true,
  xhigh: true,
  max: true,
} satisfies Record<Exclude<CodexReasoningEffort, "none" | "ultra">, true>;

const isNativeReasoningEffort = (value: unknown): boolean =>
  typeof value === "string" &&
  Object.prototype.hasOwnProperty.call(nativeReasoningEfforts, value);

/**
 * Return whether the catalog declaration actually exposes native graded
 * effort. Canonical support/control fields outrank residual legacy values;
 * boolean/budget controls and Codex-only Ultra cannot invent an effort ladder.
 */
export function codexCatalogRowHasReasoningEffort(
  row: Pick<CodexCatalogModel, "reasoning">,
): boolean {
  const declaration = row.reasoning;
  if (
    !declaration ||
    typeof declaration !== "object" ||
    Array.isArray(declaration)
  )
    return false;
  // Older catalog declarations could omit support/control fields altogether.
  // Preserve that declaration-only compatibility for this inclusion filter;
  // the shared normalizer still gives every explicit canonical status priority.
  const capability = normalizeCodexReasoning({
    ...declaration,
    supported: declaration.supported ?? true,
  }) as CodexModelReasoningCapability;
  if (
    capability.supportStatus !== "confirmed_supported" ||
    capability.controlKind !== "graded" ||
    !["string", "reasoning_object"].includes(capability.upstream?.format) ||
    !["reasoning_effort", "reasoning.effort"].includes(
      capability.upstream?.parameter,
    )
  ) {
    return false;
  }
  const efforts = capability.supportedEfforts;
  return (
    Array.isArray(efforts) &&
    efforts.every(
      (effort) => effort === "none" || isNativeReasoningEffort(effort),
    ) &&
    efforts.some(isNativeReasoningEffort)
  );
}

/**
 * Enable exactly the catalog rows that advertise a reasoning effort while
 * retaining every row (including excluded inventory) for later editing.
 */
export function selectOnlyCodexCatalogRowsWithReasoningEffort<
  T extends CodexCatalogModel,
>(rows: readonly T[]): Array<T & { enabled: boolean }> {
  return rows.map((row) => ({
    ...row,
    enabled: codexCatalogRowHasReasoningEffort(row),
  }));
}

function missingCapabilityPatch(
  row: CodexCatalogRowLike,
  fetched: FetchedCodexCatalogModel,
  refreshCapabilities = false,
  clearAbsentReasoning = false,
): Partial<CodexCatalogRowLike> {
  const patch: Partial<CodexCatalogRowLike> = {};
  const fetchedModalities = fetched.inputModalities?.length
    ? [...fetched.inputModalities]
    : undefined;
  const currentModalities = row.inputModalities ?? row.input_modalities;
  const currentTextOnly = row.textOnly ?? row.text_only;
  const currentImage =
    row.supportsImage ??
    row.supports_image ??
    row.vision ??
    (typeof currentTextOnly === "boolean" ? !currentTextOnly : undefined);
  const fetchedImage =
    typeof fetched.supportsImage === "boolean"
      ? fetched.supportsImage
      : fetchedModalities?.some((value) => value.toLowerCase() === "image");
  if (
    fetchedModalities &&
    (refreshCapabilities ||
      (!Array.isArray(currentModalities) &&
        (typeof currentImage !== "boolean" ||
          currentImage ===
            fetchedModalities.some(
              (value) => value.toLowerCase() === "image",
            ))))
  ) {
    patch.inputModalities = fetchedModalities;
  }
  if (
    typeof fetchedImage === "boolean" &&
    (refreshCapabilities ||
      (typeof currentImage !== "boolean" &&
        (!Array.isArray(currentModalities) ||
          fetchedImage ===
            currentModalities.some(
              (value) => value.toLowerCase() === "image",
            ))))
  ) {
    patch.supportsImage = fetchedImage;
  }
  if (
    typeof fetched.supportsParallelToolCalls === "boolean" &&
    (refreshCapabilities ||
      typeof (
        row.supportsParallelToolCalls ?? row.supports_parallel_tool_calls
      ) !== "boolean")
  ) {
    patch.supportsParallelToolCalls = fetched.supportsParallelToolCalls;
  }
  if (fetched.protocolCapability) {
    patch.protocolCapability = fetched.protocolCapability;
  }
  // Provider metadata is authoritative for automatic/built-in declarations,
  // but an explicit user declaration remains the single source of truth.
  if (fetched.reasoning && !isExplicitCodexReasoningCapability(row.reasoning)) {
    patch.reasoning = fetched.reasoning;
  } else if (
    clearAbsentReasoning &&
    !fetched.reasoning &&
    !isExplicitCodexReasoningCapability(row.reasoning) &&
    Object.prototype.hasOwnProperty.call(row, "reasoning")
  ) {
    // A complete refresh owns automatic metadata. Remove stale declarations
    // when the provider no longer returns reasoning information; preserve an
    // explicit user declaration above.
    patch.reasoning = undefined;
  }
  return patch;
}

function refreshedCapabilityPatch(
  row: CodexCatalogRowLike,
  fetched: FetchedCodexCatalogModel,
  clearAbsentReasoning = false,
): Partial<CodexCatalogRowLike> {
  const patch = missingCapabilityPatch(
    row,
    fetched,
    true,
    clearAbsentReasoning,
  );
  if (typeof patch.supportsImage === "boolean") {
    const supportsImage = patch.supportsImage;
    const modalities =
      patch.inputModalities ?? row.inputModalities ?? row.input_modalities;
    if (Array.isArray(modalities)) {
      const hasImage = modalities.some(
        (value) => value.trim().toLowerCase() === "image",
      );
      patch.inputModalities = supportsImage
        ? hasImage
          ? [...modalities]
          : [...modalities, "image"]
        : modalities.filter((value) => value.trim().toLowerCase() !== "image");
    }
    // Refresh one capability atomically across aliases already persisted on
    // the row; stale text-only/vision fields would contradict the new value.
    for (const key of ["supports_image", "vision"] as const) {
      if (Object.prototype.hasOwnProperty.call(row, key)) {
        patch[key] = supportsImage;
      }
    }
    for (const key of ["textOnly", "text_only"] as const) {
      if (Object.prototype.hasOwnProperty.call(row, key)) {
        patch[key] = !supportsImage;
      }
    }
  }
  if (
    patch.inputModalities &&
    Object.prototype.hasOwnProperty.call(row, "input_modalities")
  ) {
    patch.input_modalities = patch.inputModalities;
  }
  if (typeof patch.supportsParallelToolCalls === "boolean") {
    patch.supports_parallel_tool_calls = patch.supportsParallelToolCalls;
  }
  return patch;
}

function fetchedIdentityPatch(
  row: Partial<CodexCatalogRowLike>,
  fetched: FetchedCodexCatalogModel,
  refresh: boolean,
): Partial<CodexCatalogRowLike> {
  const patch: Partial<CodexCatalogRowLike> = {};
  const identity = normalizeModelIdentityMetadata(fetched);
  for (const key of ["canonicalSlug", "slug", "name"] as const) {
    const value = identity[key];
    if (value && (refresh || !hasValue(row[key]))) patch[key] = value;
  }
  if (identity.aliases) {
    if (!row.aliases || Object.keys(row.aliases).length === 0) {
      patch.aliases = identity.aliases;
    }
  }
  const displayName =
    nonEmptyString(fetched.displayName) || nonEmptyString(fetched.name);
  const currentDisplayName =
    nonEmptyString(row.displayName) || nonEmptyString(row.display_name);
  if (
    displayName &&
    (!currentDisplayName ||
      currentDisplayName === nonEmptyString(row.model) ||
      currentDisplayName === nonEmptyString(row.upstreamModel))
  ) {
    patch.displayName = displayName;
  }
  return patch;
}

/** Remove explicitly remote-bound rows absent from a complete authoritative fetch. */
export function pruneMissingRemoteCodexCatalogRows<
  T extends CodexCatalogRowLike,
  Fetched extends ModelIdentityShape,
>(
  rows: T[],
  fetchedModels: Fetched[],
  options?: {
    maxRemovalRatio?: number;
    /** Treat rows without an explicit upstream binding as remote inventory too. */
    includeUnboundRows?: boolean;
    /** Keep the row for editing, but make an absent remote model non-routable. */
    markMissingDisabled?: boolean;
  },
): Pick<
  CatalogSyncResult<T>,
  "rows" | "removed" | "removedModels" | "removalSuppressed" | "missingRows"
> {
  const fetchedIdentities = new Set(
    fetchedModels.flatMap((model) => modelIdentityValues(model)),
  );
  const wireIdentities = new Set(fetchedModels.flatMap(fetchedWireIdentities));
  const consideredRows = rows.filter(
    (row) =>
      options?.includeUnboundRows === true || rowExplicitUpstreamModel(row),
  );
  const missing = new Set(
    consideredRows.filter((row) => {
      const explicitWire = catalogModelIdentity(rowExplicitUpstreamModel(row));
      return explicitWire
        ? !wireIdentities.has(explicitWire)
        : !rowIdentities(row).some((identity) =>
            fetchedIdentities.has(identity),
          );
    }),
  );
  const missingRows = [...missing];
  const removedModels = missingRows
    .filter((row) => !options?.markMissingDisabled || row.enabled !== false)
    .map((row) => row.model);
  const consideredCount = options?.markMissingDisabled
    ? consideredRows.filter((row) => row.enabled !== false).length
    : consideredRows.length;
  const maxRemovalRatio = options?.maxRemovalRatio ?? 0;
  const removalSuppressed =
    maxRemovalRatio > 0 &&
    consideredCount > 0 &&
    removedModels.length > 0 &&
    removedModels.length / consideredCount > maxRemovalRatio;
  if (removalSuppressed) {
    return { rows, removed: 0, removedModels, removalSuppressed, missingRows };
  }
  if (options?.markMissingDisabled) {
    return {
      rows: rows.map((row) =>
        missing.has(row) && row.enabled !== false
          ? ({ ...row, enabled: false } as T)
          : row,
      ),
      removed: 0,
      removedModels,
      removalSuppressed: false,
      missingRows,
    };
  }
  return {
    rows: rows.filter((row) => !missing.has(row)),
    removed: removedModels.length,
    removedModels,
    removalSuppressed: false,
    missingRows,
  };
}

/** Reconcile remote /models results without destroying user intent. */
export function reconcileFetchedCodexCatalogRows<T extends CodexCatalogRowLike>(
  rows: T[],
  fetchedModels: FetchedCodexCatalogModel[],
  source: CodexCatalogSyncSource,
  options: {
    appendNew: boolean;
    createRow: (seed: CodexCatalogRowSeed) => T;
    existingMetadataMode?: ExistingCatalogMetadataMode;
    removeMissingRemote?: boolean;
    includeUnboundRemoteRows?: boolean;
    markMissingRemoteDisabled?: boolean;
    newRowEnabled?: boolean;
    contextWindowFormat?: "number" | "string";
    inferContextWindow?: boolean;
    maxRemovalRatio?: number;
  },
): CatalogSyncResult<T> {
  // Preserve the row-layer representation (notably string context windows) while
  // matching identities through the shared model identity contract.
  const next = [...rows];
  const requestIdentityOwners = new Map<string, number | null>();
  const wireIdentityOwners = new Map<string, number | null>();
  const identityOwners = new Map<string, number | null>();
  // Resolve ownership from the complete inventory before any row is changed.
  // Exact request IDs win; overlapping aliases never choose an arbitrary model.
  const registerIdentity = (
    owners: Map<string, number | null>,
    identity: string,
    index: number,
  ) => {
    if (!owners.has(identity)) {
      owners.set(identity, index);
    } else if (owners.get(identity) !== index) {
      owners.set(identity, null);
    }
  };
  fetchedModels.forEach((fetched, index) => {
    const requestIdentity =
      catalogModelIdentity(fetched.id) ||
      catalogModelIdentity(fetched.upstreamModel) ||
      catalogModelIdentity(fetched.upstream_model);
    if (!requestIdentity) return;
    registerIdentity(requestIdentityOwners, requestIdentity, index);
    for (const identity of fetchedWireIdentities(fetched)) {
      registerIdentity(wireIdentityOwners, identity, index);
    }
    for (const identity of modelIdentityValues(fetched)) {
      registerIdentity(identityOwners, identity, index);
    }
  });
  const existingIndicesByFetchedIndex = new Map<number, number[]>();
  rows.forEach((row, index) => {
    const explicitWire = catalogModelIdentity(rowExplicitUpstreamModel(row));
    const requestIdentity = explicitWire || catalogModelIdentity(row.model);
    let fetchedIndex = requestIdentityOwners.get(requestIdentity);
    if (fetchedIndex === undefined) {
      if (explicitWire) {
        fetchedIndex = wireIdentityOwners.get(explicitWire);
      } else {
        const owners = new Set(
          rowIdentities(row)
            .map((identity) =>
              requestIdentityOwners.has(identity)
                ? requestIdentityOwners.get(identity)
                : identityOwners.get(identity),
            )
            .filter((owner) => owner !== undefined),
        );
        if (owners.size === 1) fetchedIndex = owners.values().next().value;
      }
    }
    if (typeof fetchedIndex !== "number") return;
    const indices = existingIndicesByFetchedIndex.get(fetchedIndex) ?? [];
    indices.push(index);
    existingIndicesByFetchedIndex.set(fetchedIndex, indices);
  });
  let hydrated = 0;
  let added = 0;
  const updated: string[] = [];
  const updatedIndices = new Set<number>();
  const protocolDeclarationIndices = new Set<number>();
  const refresh = options.existingMetadataMode === "refresh";
  const preserve = options.existingMetadataMode === "preserve";
  const removeMissingRemote = !preserve && options.removeMissingRemote === true;
  const normalizeNewMetadata = refresh || preserve;
  const contextSource =
    options.inferContextWindow === false
      ? undefined
      : { ...source, existingModels: indexExistingCodexContextModels(rows) };

  for (const [fetchedIndex, fetched] of fetchedModels.entries()) {
    const wireModel =
      nonEmptyString(fetched.upstreamModel) ||
      nonEmptyString(fetched.upstream_model) ||
      nonEmptyString(fetched.id);
    const model = nonEmptyString(fetched.id) || wireModel;
    const fetchedIdentities = modelIdentityValues(fetched);
    if (!wireModel || !model || fetchedIdentities.length === 0) continue;
    const existingIndices = existingIndicesByFetchedIndex.get(fetchedIndex);
    if (preserve && existingIndices) continue;
    if (!existingIndices && !options.appendNew) continue;
    const contextWindow = contextSource
      ? resolveFetchedCodexModelContextWindow(fetched, contextSource)
      : fetched.contextWindow;
    for (const existingIndex of existingIndices ?? []) {
      const row = next[existingIndex];
      if (fetched.protocolCapability) {
        protocolDeclarationIndices.add(existingIndex);
      }
      const patch: Partial<CodexCatalogRowLike> = {};
      const currentUpstream = rowExplicitUpstreamModel(row);
      if (
        (!currentUpstream &&
          catalogModelIdentity(wireModel) !==
            catalogModelIdentity(row.model)) ||
        (refresh &&
          currentUpstream &&
          catalogModelIdentity(currentUpstream) !==
            catalogModelIdentity(wireModel))
      ) {
        patch.upstreamModel = wireModel;
      }
      if (
        contextWindow &&
        (refresh || !hasValue(row.contextWindow ?? row.context_window)) &&
        String(row.contextWindow ?? row.context_window ?? "") !==
          String(contextWindow)
      ) {
        patch.contextWindow =
          options.contextWindowFormat === "number"
            ? contextWindow
            : String(contextWindow);
      }
      Object.assign(
        patch,
        refresh
          ? refreshedCapabilityPatch(row, fetched, removeMissingRemote)
          : missingCapabilityPatch(row, fetched),
      );
      Object.assign(patch, fetchedIdentityPatch(row, fetched, refresh));
      const patchRecord = patch as Record<string, unknown>;
      const rowRecord = row as Record<string, unknown>;
      for (const [key, value] of Object.entries(patchRecord)) {
        if (jsonValuesEqual(rowRecord[key], value)) delete patchRecord[key];
      }
      if (Object.keys(patch).length > 0) {
        const updatedRow = { ...row, ...patch } as T;
        if (
          Object.prototype.hasOwnProperty.call(patch, "reasoning") &&
          patch.reasoning === undefined
        ) {
          delete (updatedRow as Record<string, unknown>).reasoning;
        }
        next[existingIndex] = updatedRow;
        hydrated += 1;
        updated.push(model);
        updatedIndices.add(existingIndex);
      }
    }
    if (existingIndices?.length) continue;
    const seed: CodexCatalogRowSeed = {
      model,
      upstreamModel: wireModel,
      displayName: model,
      ...(options.newRowEnabled !== undefined
        ? { enabled: options.newRowEnabled }
        : { enabled: false }),
      ...(contextWindow
        ? {
            contextWindow:
              options.contextWindowFormat === "number"
                ? contextWindow
                : String(contextWindow),
          }
        : {}),
      ...fetchedIdentityPatch({}, fetched, true),
      ...(fetched.inputModalities?.length
        ? { inputModalities: [...fetched.inputModalities] }
        : {}),
      ...(typeof fetched.supportsImage === "boolean"
        ? { supportsImage: fetched.supportsImage }
        : {}),
      ...(typeof fetched.supportsParallelToolCalls === "boolean"
        ? { supportsParallelToolCalls: fetched.supportsParallelToolCalls }
        : {}),
      ...(fetched.reasoning ? { reasoning: fetched.reasoning } : {}),
      ...(fetched.protocolCapability
        ? { protocolCapability: fetched.protocolCapability }
        : {}),
    };
    const created = options.createRow({
      ...seed,
      ...(normalizeNewMetadata && fetched.inputModalities?.length
        ? { input_modalities: [...fetched.inputModalities] }
        : {}),
      ...(normalizeNewMetadata && typeof fetched.supportsImage === "boolean"
        ? { supports_image: fetched.supportsImage }
        : {}),
      ...(normalizeNewMetadata &&
      typeof fetched.supportsParallelToolCalls === "boolean"
        ? { supports_parallel_tool_calls: fetched.supportsParallelToolCalls }
        : {}),
      ...(normalizeNewMetadata
        ? refreshedCapabilityPatch(seed as CodexCatalogRowLike, fetched)
        : missingCapabilityPatch(seed as CodexCatalogRowLike, fetched)),
    });
    next.push(created);
    if (fetched.protocolCapability) {
      protocolDeclarationIndices.add(next.length - 1);
    }
    added += 1;
  }

  // A complete successful refresh owns API declarations too. Partial key-group
  // fetches and failures must not erase the last usable capability snapshot.
  if (removeMissingRemote) {
    next.forEach((row, index) => {
      if (
        row.protocolCapability === undefined ||
        protocolDeclarationIndices.has(index)
      ) {
        return;
      }
      const { protocolCapability: _capability, ...updatedRow } = row;
      next[index] = updatedRow as T;
      if (!updatedIndices.has(index)) {
        hydrated += 1;
        updated.push(row.model);
      }
    });
  }

  const authoritativeResult = removeMissingRemote
    ? pruneMissingRemoteCodexCatalogRows(next, fetchedModels, {
        includeUnboundRows: options.includeUnboundRemoteRows,
        markMissingDisabled: options.markMissingRemoteDisabled,
        maxRemovalRatio: options.maxRemovalRatio,
      })
    : {
        rows: next,
        removed: 0,
        removedModels: [],
        removalSuppressed: false,
        missingRows: [],
      };
  return {
    rows: authoritativeResult.rows,
    added,
    hydrated,
    updated,
    removed: authoritativeResult.removed,
    removedModels: authoritativeResult.removedModels,
    removalSuppressed: authoritativeResult.removalSuppressed,
    missingRows: authoritativeResult.missingRows,
  };
}
