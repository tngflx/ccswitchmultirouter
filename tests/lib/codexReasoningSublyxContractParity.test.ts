import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import type { CodexModelReasoningCapability } from "@/types";
import { normalizeCodexReasoningCapabilityForProvider } from "@/lib/codexReasoningProviderIdentity";

const rustSource = readFileSync(
  path.resolve(
    process.cwd(),
    "src-tauri/src/proxy/providers/codex_reasoning.rs",
  ),
  "utf8",
);
const tsSource = readFileSync(
  path.resolve(process.cwd(), "src/lib/codexReasoningProviderIdentity.ts"),
  "utf8",
);
const rustContract = rustSource.slice(
  rustSource.indexOf("pub fn sublyx_reasoning_capability_for_model("),
  rustSource.indexOf("pub fn normalize_sublyx_reasoning_capability_for_model("),
);
function quotedValues(source: string, pattern: RegExp): string[] {
  const match = source.match(pattern);
  expect(
    match,
    "contract declaration must remain identifiable by this parity guard",
  ).not.toBeNull();
  return [...match![1].matchAll(/"([^"]+)"/g)].map((value) => value[1]);
}
const rustMaxFamilies = quotedValues(
  rustContract,
  /let supports_native_max = \[([\s\S]*?)\]/,
);
const tsMaxFamilies = quotedValues(
  tsSource,
  /const knownNativeMaxModels = \[([\s\S]*?)\]/,
);
const nativeBaseEfforts = quotedValues(
  rustContract,
  /let mut supported_efforts = vec!\[([\s\S]*?)\]/,
);
const rustDefault = rustContract.match(
  /default_effort: Some\("([^"]+)"\.to_string\(\)\)/,
)?.[1];
const rustUltraTarget = rustContract.includes(
  "provider_effort: Some(if supports_native_max",
)
  ? "max"
  : rustContract.match(
      /provider_effort: Some\("([^"]+)"\.to_string\(\)\)/,
    )?.[1];
const legacyCapability: CodexModelReasoningCapability = {
  // Maintained legacy provenance, not an explicit user-owned subset.
  source: "sublyx",
  supported: true,
  supportedEfforts: ["low", "medium", "high"],
  disableAllowed: false,
  upstream: {
    format: "string",
    parameter: "reasoning_effort",
    effortMap: { low: "low", medium: "medium", high: "high" },
  },
};
const identity = {
  providerName: "Sublyx",
  baseUrl: "https://api.sublyx.org/v1",
};

describe("Sublyx maintained reasoning TS/Rust contract parity", () => {
  it("keeps the exact native Max family allowlist synchronized", () => {
    expect([...tsMaxFamilies].sort()).toEqual([...rustMaxFamilies].sort());
    expect(rustContract).toContain(
      'upstream == *known || upstream.starts_with(&format!("{known}-"))',
    );
    expect(rustContract).toContain(
      "provider_effort: Some(if supports_native_max",
    );
    expect(nativeBaseEfforts).toEqual(["low", "medium", "high", "xhigh"]);
    expect(rustDefault).toBe("medium");
    expect(rustUltraTarget).toBe("max");
  });

  it.each(
    rustMaxFamilies.flatMap((model) => [
      model,
      `${model}-sublyx`,
      `${model}-preview-sublyx`,
      model.toUpperCase(),
    ]),
  )(
    "preserves native Max independently from synthetic Ultra for %s",
    (model) => {
      const capability = normalizeCodexReasoningCapabilityForProvider(
        model,
        legacyCapability,
        identity,
      );
      expect(capability.supportedEfforts).toEqual([
        ...nativeBaseEfforts,
        "max",
      ]);
      expect(capability.upstream.effortMap).toEqual(
        Object.fromEntries(
          [...nativeBaseEfforts, "max"].map((effort) => [effort, effort]),
        ),
      );
      expect(capability.defaultEffort).toBe(rustDefault);
      expect(capability.upstream.format).toBe("reasoning_object");
      expect(capability.upstream.parameter).toBe("reasoning.effort");
      expect(capability.codexUltraOrchestration).toEqual({
        enabled: true,
        providerEffort: rustUltraTarget,
      });
      expect(capability.supportedEfforts).not.toContain("ultra");
      expect(capability.upstream.effortMap).not.toHaveProperty("ultra");
    },
  );

  it("does not broaden unknown GPT models or cross provider ownership", () => {
    const unknown = normalizeCodexReasoningCapabilityForProvider(
      "gpt-unknown-sublyx",
      legacyCapability,
      identity,
    );
    expect(unknown.supportedEfforts).toEqual(nativeBaseEfforts);
    expect(unknown.supportedEfforts).not.toContain("max");
    const otherProvider = {
      providerName: "OpenRouter",
      baseUrl: "https://openrouter.ai/api/v1",
    };
    expect(
      normalizeCodexReasoningCapabilityForProvider(
        "gpt-6-sol-sublyx",
        legacyCapability,
        otherProvider,
      ),
    ).toBe(legacyCapability);
  });

  it("gives Sublyx Gemini models the maintained effort ladder without native Max", () => {
    const gemini = normalizeCodexReasoningCapabilityForProvider(
      "gemini-4-argon",
      legacyCapability,
      identity,
    );
    expect(gemini.supportedEfforts).toEqual(nativeBaseEfforts);
    expect(gemini.supportedEfforts).not.toContain("max");
    expect(gemini.defaultEffort).toBe("medium");
    expect(gemini.upstream.effortMap).toEqual(
      Object.fromEntries(nativeBaseEfforts.map((effort) => [effort, effort])),
    );
    const geminiVariant = normalizeCodexReasoningCapabilityForProvider(
      "gemini-4-hydrogen-xhigh-sublyx",
      legacyCapability,
      identity,
    );
    expect(geminiVariant.supportedEfforts).toEqual(nativeBaseEfforts);
    // GPT native Max is untouched by the Gemini branch.
    expect(
      normalizeCodexReasoningCapabilityForProvider(
        "gpt-6.2-sol",
        legacyCapability,
        identity,
      ).supportedEfforts,
    ).toEqual([...nativeBaseEfforts, "max"]);
  });

  it.each(rustMaxFamilies)(
    "retargets the saved maintained Ultra default for %s without changing native Max",
    (model) => {
      const capability = normalizeCodexReasoningCapabilityForProvider(
        model,
        {
          ...legacyCapability,
          supportedEfforts: ["low", "medium", "high", "xhigh", "max"],
          upstream: {
            format: "reasoning_object",
            parameter: "reasoning.effort",
            effortMap: {
              low: "low",
              medium: "medium",
              high: "high",
              xhigh: "xhigh",
              max: "max",
            },
          },
          codexUltraOrchestration: { enabled: true, providerEffort: "xhigh" },
        },
        identity,
      );

      expect(capability.upstream.effortMap?.max).toBe("max");
      expect(capability.codexUltraOrchestration?.providerEffort).toBe(
        rustUltraTarget,
      );
    },
  );
});
