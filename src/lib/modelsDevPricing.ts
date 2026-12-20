import type { ModelPricing, ModelsDevSyncConfig } from "@/types/usage";

export interface AutomaticModelPricing extends Omit<
  ModelPricing,
  "cacheReadCostPerMillion" | "cacheCreationCostPerMillion"
> {
  cacheReadCostPerMillion?: string;
  cacheCreationCostPerMillion?: string;
  provenance: {
    source: "models_dev";
    sourceModelKey: string;
    fetchedAt: number;
    confidence: "reference";
  };
}

export const MODELS_DEV_API_URL = "https://models.dev/api.json";
const MODELS_DEV_FETCH_TIMEOUT_MS = 15_000;

export interface ModelsDevCost {
  input?: number;
  output?: number;
  cache_read?: number;
  cache_write?: number;
}

export interface ModelsDevModalities {
  input?: string[];
  output?: string[];
}

export interface ModelsDevModel {
  id?: string;
  name?: string;
  release_date?: string;
  cost?: ModelsDevCost;
  modalities?: ModelsDevModalities;
  status?: string;
}

export interface ModelsDevProvider {
  id?: string;
  name?: string;
  models?: Record<string, ModelsDevModel>;
}

export type ModelsDevResponse = Record<string, ModelsDevProvider>;

export interface ModelsDevEntry {
  key: string;
  providerId: string;
  providerName: string;
  modelId: string;
  normalizedId: string;
  modelName: string;
  releaseDate: string;
  input: number;
  output: number;
  cacheRead?: number;
  cacheWrite?: number;
}

const NON_TEXT_MODEL_MARKERS = [
  "audio",
  "deprecated",
  "embedding",
  "image",
  "moderation",
  "realtime",
  "transcribe",
  "tts",
  "video",
];
const NON_TEXT_OUTPUT_MODALITIES = new Set(["audio", "image", "video"]);

const isValidPrice = (value: unknown): value is number =>
  typeof value === "number" &&
  Number.isFinite(value) &&
  value >= 0 &&
  value < 1e12;

const isTextPricingModel = (modelId: string, model?: ModelsDevModel) => {
  if (
    typeof model?.status === "string" &&
    model.status.toLowerCase() === "deprecated"
  )
    return false;

  const outputModalities = (
    Array.isArray(model?.modalities?.output)
      ? model.modalities.output
      : undefined
  )
    ?.filter((modality): modality is string => typeof modality === "string")
    .map((modality) => modality.toLowerCase());
  if (
    outputModalities?.length &&
    (!outputModalities.includes("text") ||
      outputModalities.some((modality) =>
        NON_TEXT_OUTPUT_MODALITIES.has(modality),
      ))
  ) {
    return false;
  }

  const searchableName = `${modelId} ${model?.name ?? ""}`.toLowerCase();
  return !NON_TEXT_MODEL_MARKERS.some((marker) =>
    searchableName.includes(marker),
  );
};

export function normalizeModelIdForPricing(modelId: string): string {
  const afterSlash = modelId.slice(modelId.lastIndexOf("/") + 1);
  const beforeColon = afterSlash.split(":")[0] ?? "";
  let normalized = beforeColon.trim().replace(/@/g, "-").toLowerCase();
  if (normalized.endsWith("[1m]")) {
    normalized = normalized.slice(0, -"[1m]".length).trim();
  }
  return normalized;
}

export function formatPrice(value: number | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0)
    return "0";
  if (value >= 1e12) return "0";
  const trimmed = value.toFixed(6).replace(/0+$/, "").replace(/\.$/, "");
  return trimmed || "0";
}

export function flattenModels(data: ModelsDevResponse): ModelsDevEntry[] {
  const entries: ModelsDevEntry[] = [];
  if (!data || typeof data !== "object" || Array.isArray(data)) return entries;
  for (const [providerId, provider] of Object.entries(data)) {
    if (
      !provider ||
      typeof provider !== "object" ||
      Array.isArray(provider) ||
      !provider.models ||
      typeof provider.models !== "object" ||
      Array.isArray(provider.models)
    )
      continue;
    const providerName =
      typeof provider.name === "string" ? provider.name : providerId;
    for (const [modelId, model] of Object.entries(provider.models ?? {})) {
      if (!model || typeof model !== "object" || Array.isArray(model)) continue;
      if (!isTextPricingModel(modelId, model)) continue;
      const cost = model?.cost;
      const input = typeof cost?.input === "number" ? cost.input : null;
      const output = typeof cost?.output === "number" ? cost.output : null;
      if (
        input === null ||
        output === null ||
        !Number.isFinite(input) ||
        !Number.isFinite(output) ||
        input < 0 ||
        output < 0 ||
        input >= 1e12 ||
        output >= 1e12 ||
        (cost?.cache_read !== undefined && !isValidPrice(cost.cache_read)) ||
        (cost?.cache_write !== undefined && !isValidPrice(cost.cache_write))
      ) {
        continue;
      }
      const normalizedId = normalizeModelIdForPricing(modelId);
      if (!normalizedId) continue;
      entries.push({
        key: `${providerId}/${modelId}`,
        providerId,
        providerName,
        modelId,
        normalizedId,
        modelName: typeof model.name === "string" ? model.name : modelId,
        releaseDate:
          typeof model?.release_date === "string" ? model.release_date : "",
        input,
        output,
        cacheRead:
          typeof cost?.cache_read === "number" &&
          Number.isFinite(cost.cache_read) &&
          cost.cache_read >= 0
            ? cost.cache_read
            : undefined,
        cacheWrite:
          typeof cost?.cache_write === "number" &&
          Number.isFinite(cost.cache_write) &&
          cost.cache_write >= 0
            ? cost.cache_write
            : undefined,
      });
    }
  }
  entries.sort(
    (a, b) =>
      b.releaseDate.localeCompare(a.releaseDate) ||
      a.modelName.localeCompare(b.modelName),
  );
  return entries;
}

let modelsDevFetchInFlight: Promise<ModelsDevResponse> | null = null;

async function performModelsDevPricingFetch(): Promise<ModelsDevResponse> {
  const controller = new AbortController();
  const timeout = window.setTimeout(
    () => controller.abort(),
    MODELS_DEV_FETCH_TIMEOUT_MS,
  );
  try {
    const response = await fetch(MODELS_DEV_API_URL, {
      signal: controller.signal,
    });
    if (!response.ok) {
      throw new Error(`HTTP ${response.status}`);
    }
    const payload: unknown = await response.json();
    if (!payload || typeof payload !== "object" || Array.isArray(payload)) {
      throw new Error("Invalid models.dev pricing response");
    }
    return payload as ModelsDevResponse;
  } finally {
    window.clearTimeout(timeout);
  }
}

/** Share one active catalog download across the picker and auto-sync consumers. */
export function fetchModelsDevPricing(): Promise<ModelsDevResponse> {
  const active = modelsDevFetchInFlight;
  if (active) return active;

  const promise = performModelsDevPricingFetch();
  modelsDevFetchInFlight = promise;
  void promise.then(
    () => {
      if (modelsDevFetchInFlight === promise) modelsDevFetchInFlight = null;
    },
    () => {
      if (modelsDevFetchInFlight === promise) modelsDevFetchInFlight = null;
    },
  );
  return promise;
}

const COMMON_MODEL_LIMIT_PER_FAMILY = 6;

interface CommonFamilyRule {
  id: string;
  providers: ReadonlySet<string>;
  matches: (modelId: string) => boolean;
}

const COMMON_FAMILY_RULES: CommonFamilyRule[] = [
  {
    id: "claude",
    providers: new Set(["anthropic"]),
    matches: (modelId) => modelId.startsWith("claude-"),
  },
  {
    id: "gpt",
    providers: new Set(["openai"]),
    matches: (modelId) =>
      modelId.startsWith("gpt-") ||
      modelId.startsWith("o1-") ||
      modelId.startsWith("o3-") ||
      modelId.startsWith("o4-"),
  },
  {
    id: "gemini",
    providers: new Set(["google"]),
    matches: (modelId) => modelId.startsWith("gemini-"),
  },
  {
    id: "grok",
    providers: new Set(["xai"]),
    matches: (modelId) => modelId.startsWith("grok-"),
  },
  {
    id: "deepseek",
    providers: new Set(["deepseek"]),
    matches: (modelId) => modelId.startsWith("deepseek-"),
  },
  {
    id: "qwen",
    providers: new Set(["alibaba"]),
    matches: (modelId) => modelId.startsWith("qwen"),
  },
  {
    id: "mimo",
    providers: new Set(["xiaomi"]),
    matches: (modelId) => modelId.startsWith("mimo-"),
  },
  {
    id: "longcat",
    providers: new Set(["longcat"]),
    matches: (modelId) => modelId.startsWith("longcat-"),
  },
  {
    id: "kimi",
    providers: new Set(["moonshotai"]),
    matches: (modelId) => modelId.startsWith("kimi-"),
  },
  {
    id: "minimax",
    providers: new Set(["minimax-cn"]),
    matches: (modelId) => modelId.startsWith("minimax-m"),
  },
  {
    id: "glm",
    providers: new Set(["zai"]),
    matches: (modelId) => modelId.startsWith("glm-"),
  },
];

/** Pick a bounded, canonical set of recent chat/coding models per family. */
export function getCommonModelKeys(entries: ModelsDevEntry[]): Set<string> {
  const keys = new Set<string>();
  for (const rule of COMMON_FAMILY_RULES) {
    let count = 0;
    for (const entry of entries) {
      if (
        rule.providers.has(entry.providerId) &&
        rule.matches(entry.modelId.toLowerCase())
      ) {
        keys.add(entry.key);
        count += 1;
        if (count >= COMMON_MODEL_LIMIT_PER_FAMILY) break;
      }
    }
  }
  return keys;
}

function isManufacturerEntry(entry: ModelsDevEntry): boolean {
  return COMMON_FAMILY_RULES.some(
    (rule) =>
      rule.providers.has(entry.providerId) &&
      rule.matches(entry.modelId.toLowerCase()),
  );
}

function selectCanonicalEntry(
  entries: ModelsDevEntry[],
  normalizedId: string,
): ModelsDevEntry | undefined {
  const candidates = entries.filter(
    (entry) => entry.normalizedId === normalizedId,
  );
  return candidates.find(isManufacturerEntry) ?? candidates[0];
}

function activeModelMatches(
  entry: ModelsDevEntry,
  activeModelId: string,
): boolean {
  const active = normalizeModelIdForPricing(activeModelId);
  if (!active || active === entry.normalizedId)
    return active === entry.normalizedId;
  // Only accept provider-established suffix forms. This covers dated and
  // effort variants without guessing a model family from a shared prefix.
  const suffixes = ["-thinking", "-reasoning", "-high", "-medium", "-low"];
  const effortMatch = suffixes.some(
    (suffix) =>
      (active === `${entry.normalizedId}${suffix}` ||
        entry.normalizedId === `${active}${suffix}`) &&
      (entry.modelId.includes(suffix) || active.includes(suffix)),
  );
  const datedMatch =
    (new RegExp(`^${escapeRegExp(entry.normalizedId)}-\\d{8}$`).test(active) ||
      new RegExp(`^${escapeRegExp(active)}-\\d{8}$`).test(
        entry.normalizedId,
      )) &&
    (entry.modelId.includes("@") || /-\d{8}$/.test(active));
  return effortMatch || datedMatch;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

export function resolveModelsDevSelection(
  entries: ModelsDevEntry[],
  config: ModelsDevSyncConfig,
  activeModelIds: string[] = [],
): ModelsDevEntry[] {
  const explicit = new Set(config.selectedModelKeys);
  const excluded = new Set(config.excludedCommonModelKeys);
  const common = config.includeCommonModels
    ? getCommonModelKeys(entries)
    : new Set<string>();
  const preferredIds = new Set(
    entries
      .filter((entry) => common.has(entry.key) && !excluded.has(entry.key))
      .map((entry) => entry.normalizedId),
  );
  const selected = entries.filter(
    (entry) =>
      explicit.has(entry.key) ||
      (common.has(entry.key) && !excluded.has(entry.key)),
  );
  for (const activeModelId of activeModelIds) {
    if (typeof activeModelId !== "string") continue;
    const match = entries.find((entry) =>
      activeModelMatches(entry, activeModelId),
    );
    if (match && !selected.some((entry) => entry.key === match.key)) {
      selected.push(selectCanonicalEntry(entries, match.normalizedId) ?? match);
    }
    if (match) preferredIds.add(match.normalizedId);
  }
  // Keep one canonical manufacturer row per normalized id. Explicit rows are
  // still retained when no manufacturer row exists for that id.
  const byId = new Map<string, ModelsDevEntry>();
  for (const entry of selected) {
    if (preferredIds.has(entry.normalizedId)) {
      const canonical = selectCanonicalEntry(entries, entry.normalizedId);
      if (canonical) {
        byId.set(entry.normalizedId, canonical);
        continue;
      }
    }
    const current = byId.get(entry.normalizedId);
    if (
      !current ||
      (!isManufacturerEntry(current) && isManufacturerEntry(entry))
    ) {
      byId.set(entry.normalizedId, entry);
    }
  }
  return Array.from(byId.values());
}

export function toModelPricing(
  entries: ModelsDevEntry[],
  fetchedAt = Date.now(),
): AutomaticModelPricing[] {
  const byModelId = new Map<string, AutomaticModelPricing>();
  for (const entry of entries) {
    if (byModelId.has(entry.normalizedId)) continue;
    byModelId.set(entry.normalizedId, {
      modelId: entry.normalizedId,
      displayName: entry.modelName,
      inputCostPerMillion: formatPrice(entry.input),
      outputCostPerMillion: formatPrice(entry.output),
      ...(entry.cacheRead === undefined
        ? {}
        : { cacheReadCostPerMillion: formatPrice(entry.cacheRead) }),
      ...(entry.cacheWrite === undefined
        ? {}
        : { cacheCreationCostPerMillion: formatPrice(entry.cacheWrite) }),
      provenance: {
        source: "models_dev",
        sourceModelKey: entry.key,
        fetchedAt,
        confidence: "reference",
      },
    });
  }
  return Array.from(byModelId.values());
}
