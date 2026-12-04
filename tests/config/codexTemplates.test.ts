import { describe, expect, it } from "vitest";
import { parse as parseToml } from "smol-toml";
import { codexProviderPresets } from "@/config/codexProviderPresets";
import { getCodexCustomTemplate } from "@/config/codexTemplates";

describe("Codex custom templates", () => {
  it("does not force Codex Goal mode in the custom provider template", () => {
    const template = getCodexCustomTemplate();
    const parsed = parseToml(template.config) as {
      features?: { goals?: boolean };
      model_providers?: Record<string, unknown>;
    };

    expect(parsed).not.toHaveProperty("disable_response_storage");
    expect(parsed).toMatchObject({
      model_provider: "custom",
      model_reasoning_effort: "high",
      model_providers: { custom: { name: "custom", wire_api: "responses" } },
    });
    expect(template.auth).toEqual({ OPENAI_API_KEY: "" });
    expect((parsed as { model?: string }).model).toBeUndefined();
    expect(parsed.features?.goals).toBeUndefined();
    expect(parsed.model_providers?.custom).toBeDefined();
    expect(
      (parsed.model_providers?.custom as { requires_openai_auth?: boolean })
        .requires_openai_auth,
    ).toBeUndefined();
  });
});

describe("Codex provider preset TOML", () => {
  it("does not write the obsolete response-storage key in any preset", () => {
    for (const preset of codexProviderPresets) {
      expect(parseToml(preset.config), preset.name).not.toHaveProperty(
        "disable_response_storage",
      );
    }
  });

  it.each([
    [
      "Tencent Hunyuan",
      { model: "hy3", model_reasoning_effort: "high" },
      { name: "hy3_tokenhub", base_url: "https://tokenhub.tencentmaas.com/v1" },
    ],
    [
      "Xiaomi MiMo",
      {
        model: "mimo-v2.5-pro",
        model_context_window: 1048576,
        model_reasoning_effort: "high",
        model_reasoning_summary: "none",
        web_search: "disabled",
      },
      { name: "xiaomi_mimo", base_url: "https://api.xiaomimimo.com/v1" },
    ],
    [
      "Azure OpenAI",
      { model_reasoning_effort: "high" },
      {
        name: "Azure OpenAI",
        base_url: "https://YOUR_RESOURCE_NAME.openai.azure.com/openai",
        env_key: "OPENAI_API_KEY",
        query_params: { "api-version": "2025-04-01-preview" },
      },
    ],
  ])(
    "preserves routing fields and options for %s",
    (name, options, provider) => {
      const preset = codexProviderPresets.find(
        (candidate) => candidate.name === name,
      );
      expect(preset).toBeDefined();
      const parsed = parseToml(preset!.config);
      expect(parsed).not.toHaveProperty("model_supports_reasoning_summaries");
      expect(parsed).toMatchObject({
        ...options,
        model_provider: "custom",
        model_providers: { custom: { ...provider, wire_api: "responses" } },
      });
    },
  );
});
