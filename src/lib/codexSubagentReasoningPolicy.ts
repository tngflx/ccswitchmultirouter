import type {
  CodexSubagentExplicitReasoningEffort,
  CodexSubagentReasoningCapability,
  CodexSubagentReasoningPolicy,
  CodexSubagentV2Config,
  CodexSubagentV2Profile,
} from "@/types/codexSubagentV2";

/**
 * Fixed reasoning choices exposed by the Sub-Agent controls. Provider-native
 * catalogs and persisted schema still understand the full canonical effort
 * vocabulary; this product-level list intentionally keeps the Sub-Agent UI
 * to the two requested choices.
 */
export const SUBAGENT_FIXED_REASONING_EFFORTS = ["high", "max"] as const;

const EXPLICIT_REASONING_EFFORTS = new Set([
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultra",
]);

export function isExplicitSubagentReasoningEffort(
  value: unknown,
): value is CodexSubagentExplicitReasoningEffort {
  return typeof value === "string" && EXPLICIT_REASONING_EFFORTS.has(value);
}

export function isSubagentReasoningPolicy(
  value: unknown,
): value is CodexSubagentReasoningPolicy {
  if (typeof value !== "object" || value === null || Array.isArray(value))
    return false;
  const { policy, effort } = value as Record<string, unknown>;
  if (policy === "fixed") return isExplicitSubagentReasoningEffort(effort);
  return (
    (policy === "delegated" ||
      policy === "model_default" ||
      policy === "disabled") &&
    effort === undefined
  );
}

/**
 * Replace a fixed effort that is no longer meaningful for the current model
 * capability. A graded capability with a narrower selectable list is kept
 * intact so users can review or deliberately repair an older saved choice.
 */
export function normalizeUnavailableFixedReasoningPolicy(
  profile: CodexSubagentV2Profile,
  capability?: CodexSubagentReasoningCapability,
): CodexSubagentV2Profile {
  if (
    !isSubagentReasoningPolicy(profile.reasoning) ||
    profile.reasoning.policy !== "fixed" ||
    !capability ||
    capability.supportKind === "unknown" ||
    capability.codexSelectableEfforts.some(isExplicitSubagentReasoningEffort)
  )
    return profile;

  return {
    ...profile,
    reasoning:
      capability.supportKind === "effort_levels" &&
      capability.providerDefaultEffort !== undefined &&
      capability.providerDefaultEffort !== null
        ? { policy: "model_default" }
        : { policy: "delegated" },
  };
}

/**
 * Apply the model-capability migration to every valid profile in a config.
 * Unknown/malformed entries are left untouched for the existing diagnostics
 * and repair flows to handle.
 */
export function normalizeUnavailableFixedReasoningPolicies(
  config: CodexSubagentV2Config,
  capabilityForModel: (
    model: string,
  ) => CodexSubagentReasoningCapability | undefined,
): CodexSubagentV2Config {
  if (
    !config ||
    typeof config.profiles !== "object" ||
    config.profiles === null ||
    Array.isArray(config.profiles)
  ) {
    return config;
  }
  let changed = false;
  const profiles = Object.fromEntries(
    Object.entries(config.profiles).map(([profileKey, profile]) => {
      if (
        typeof profile?.model !== "string" ||
        !isSubagentReasoningPolicy(profile.reasoning) ||
        profile.reasoning.policy !== "fixed"
      ) {
        return [profileKey, profile];
      }
      const normalized = normalizeUnavailableFixedReasoningPolicy(
        profile,
        capabilityForModel(profile.model),
      );
      if (normalized !== profile) changed = true;
      return [profileKey, normalized];
    }),
  ) as CodexSubagentV2Config["profiles"];
  return changed ? { ...config, profiles } : config;
}
