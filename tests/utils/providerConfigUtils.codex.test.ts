import { parse as parseToml } from "smol-toml";
import { describe, expect, it } from "vitest";
import {
  extractCodexBaseUrl,
  extractCodexExperimentalBearerToken,
  extractCodexModelName,
  extractCodexTopLevelInt,
  extractCodexWireApi,
  readCodexGoalModeOverride,
  isCodexRemoteCompactionEnabled,
  removeCodexTopLevelField,
  setCodexBaseUrl,
  setCodexGoalModeOverride,
  setCodexModelName,
  setCodexRemoteCompaction,
  setCodexTopLevelInt,
  setCodexWireApi,
  updateCodexExperimentalBearerToken,
} from "@/utils/providerConfigUtils";

describe("Codex TOML utils", () => {
  it("removes base_url line when set to empty", () => {
    const input = [
      'model_provider = "openai"',
      'base_url = "https://api.example.com/v1"',
      'model = "gpt-5-codex"',
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "");

    expect(output).not.toMatch(/^\s*base_url\s*=/m);
    expect(extractCodexBaseUrl(output)).toBeUndefined();
    expect(extractCodexModelName(output)).toBe("gpt-5-codex");
  });

  it("removes only the top-level model line when set to empty", () => {
    const input = [
      'model_provider = "openai"',
      'base_url = "https://api.example.com/v1"',
      'model = "gpt-5-codex"',
      "",
      "[profiles.default]",
      'model = "profile-model"',
      "",
    ].join("\n");

    const output = setCodexModelName(input, "");

    expect(output).not.toMatch(/^model\s*=\s*"gpt-5-codex"$/m);
    expect(output).toMatch(/^\[profiles\.default\]\nmodel = "profile-model"$/m);
    expect(extractCodexModelName(output)).toBeUndefined();
    expect(extractCodexBaseUrl(output)).toBe("https://api.example.com/v1");
  });

  it("updates existing values when non-empty", () => {
    const input = [
      'model_provider = "openai"',
      "base_url = 'https://old.example/v1'",
      'model = "old-model"',
      "",
    ].join("\n");

    const output1 = setCodexBaseUrl(input, " https://new.example/v1 \n");
    expect(extractCodexBaseUrl(output1)).toBe("https://new.example/v1");

    const output2 = setCodexModelName(output1, " new-model \n");
    expect(extractCodexModelName(output2)).toBe("new-model");
  });

  it("writes built-in OpenAI base URL through openai_base_url", () => {
    const input = ['model_provider = "openai"', 'model = "gpt-5.5"', ""].join(
      "\n",
    );

    const output = setCodexBaseUrl(input, " http://127.0.0.1:15721/v1 ");

    expect(output).toMatch(
      /^openai_base_url = "http:\/\/127\.0\.0\.1:15721\/v1"$/m,
    );
    expect(output).not.toMatch(/^\s*base_url\s*=/m);
    expect(output).not.toContain("[model_providers.openai]");
    expect(extractCodexBaseUrl(output)).toBe("http://127.0.0.1:15721/v1");
  });

  it("cleans stale OpenAI base_url entries when writing openai_base_url", () => {
    const input = [
      'model_provider = "openai"',
      'base_url = "https://stale-top-level.example/v1"',
      "",
      "[model_providers.openai]",
      'name = "OpenAI"',
      'base_url = "https://stale-table.example/v1"',
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "http://127.0.0.1:15721/v1");

    expect(output).toContain('openai_base_url = "http://127.0.0.1:15721/v1"');
    expect(output).not.toContain("stale-top-level");
    expect(output).not.toContain("stale-table");
    expect(output).not.toMatch(/^\s*base_url\s*=/m);
    expect(output).toContain('[model_providers.openai]\nname = "OpenAI"');
  });

  it("prefers openai_base_url over stale built-in OpenAI provider tables", () => {
    const input = [
      'model_provider = "openai"',
      'openai_base_url = "http://127.0.0.1:15721/v1"',
      "",
      "[model_providers.openai]",
      'base_url = "https://stale-table.example/v1"',
      "",
    ].join("\n");

    expect(extractCodexBaseUrl(input)).toBe("http://127.0.0.1:15721/v1");
  });

  it("does not treat built-in OpenAI openai_base_url as wire_api", () => {
    const input = [
      'model_provider = "openai"',
      'openai_base_url = "http://127.0.0.1:15721/v1"',
      "",
    ].join("\n");

    expect(extractCodexWireApi(input)).toBeUndefined();
  });

  it("removes built-in OpenAI openai_base_url and legacy base_url entries", () => {
    const input = [
      'model_provider = "openai"',
      'openai_base_url = "http://127.0.0.1:15721/v1"',
      'base_url = "https://stale-top-level.example/v1"',
      "",
      "[model_providers.openai]",
      'base_url = "https://stale-table.example/v1"',
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "");

    expect(output).not.toMatch(/^\s*openai_base_url\s*=/m);
    expect(output).not.toMatch(/^\s*base_url\s*=/m);
    expect(extractCodexBaseUrl(output)).toBeUndefined();
  });

  it("updates a double-quoted base_url containing single quotes without duplicating it", () => {
    const input = [
      'model_provider = "custom"',
      'model = "gpt-5.4"',
      "",
      "[model_providers.custom]",
      'name = "custom"',
      'base_url = "https://su\'us.codes/v1"',
      'wire_api = "responses"',
      "requires_openai_auth = true",
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "https://su'us'd.codes/v1");

    expect(extractCodexBaseUrl(output)).toBe("https://su'us'd.codes/v1");
    expect(output.match(/^\s*base_url\s*=/gm)).toHaveLength(1);
    expect(output).toContain("base_url = \"https://su'us'd.codes/v1\"");
  });

  it("collapses duplicate base_url lines when editing the active provider section", () => {
    const input = [
      'model_provider = "custom"',
      'model = "gpt-5.4"',
      "",
      "[model_providers.custom]",
      'name = "custom"',
      'base_url = "https://old.example/v1"',
      'base_url = "https://older.example/v1"',
      'wire_api = "responses"',
      "requires_openai_auth = true",
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "https://new.example/v1");

    expect(extractCodexBaseUrl(output)).toBe("https://new.example/v1");
    expect(output.match(/^\s*base_url\s*=/gm)).toHaveLength(1);
    expect(output).toContain('base_url = "https://new.example/v1"');
    expect(output).not.toContain("older.example");
  });

  it("reads and writes base_url in the active provider section", () => {
    const input = [
      'model_provider = "custom"',
      'model = "gpt-5.4"',
      "",
      "[model_providers.custom]",
      'name = "custom"',
      'wire_api = "responses"',
      "",
      "[profiles.default]",
      'approval_policy = "never"',
      "",
    ].join("\n");

    const output = setCodexBaseUrl(input, "https://api.example.com/v1");

    expect(output).toContain(
      '[model_providers.custom]\nname = "custom"\nwire_api = "responses"\nbase_url = "https://api.example.com/v1"',
    );
    expect(extractCodexBaseUrl(output)).toBe("https://api.example.com/v1");
  });

  it.each([
    `model_providers = { "relay.one" = { base_url = 'https://relay.example/v1', name = 'Relay {east,west}' }, sibling = { base_url = 'https://sibling.example/v1' } } # keep me`,
    `model_providers = { "relay.one".base_url = 'https://relay.example/v1', "relay.one".name = 'Relay {east,west}', sibling = { base_url = 'https://sibling.example/v1' } } # keep me`,
    `model_providers."relay.one" = { name = 'Relay {east,west}', base_url = 'https://relay.example/v1' } # keep me
model_providers.sibling = { base_url = 'https://sibling.example/v1' }`,
    `model_providers.'relay.one'.name = 'Relay {east,west}'
model_providers.'relay.one'.base_url = 'https://relay.example/v1' # keep me
model_providers.sibling.base_url = 'https://sibling.example/v1'`,
    `[model_providers]
"relay.one".name = 'Relay {east,west}'
"relay.one".base_url = 'https://relay.example/v1' # keep me
sibling.base_url = 'https://sibling.example/v1'`,
  ])(
    "edits the active inline/dotted endpoint without redefining tables",
    (providers) => {
      const input = ['model_provider = "relay.one"', providers, ""].join("\n");
      expect(extractCodexBaseUrl(input)).toBe("https://relay.example/v1");

      const cleared = setCodexBaseUrl(input, "");
      expect(extractCodexBaseUrl(cleared)).toBeUndefined();
      expect(cleared).toContain("# keep me");
      const edited = setCodexBaseUrl(cleared, "https://new.example/v1");
      expect(extractCodexBaseUrl(edited)).toBe("https://new.example/v1");

      // ProviderForm always normalizes wire_api on submit.
      const saved = setCodexWireApi(edited, "responses");
      expect(extractCodexWireApi(saved)).toBe("responses");
      const parsed = parseToml(saved);
      expect(parsed.model_providers).toEqual({
        "relay.one": {
          name: "Relay {east,west}",
          base_url: "https://new.example/v1",
          wire_api: "responses",
        },
        sibling: { base_url: "https://sibling.example/v1" },
      });
      expect(saved).not.toContain('[model_providers."relay.one"]');
      expect(saved).toContain("# keep me");
    },
  );

  it("upgrades an inline legacy OpenAI endpoint without discarding the catalog override", () => {
    const input = `model_provider = "openai"
model_providers = { openai = { model_catalog_url = 'https://chatgpt.com/backend-api/codex/models', base_url = 'https://old.example/v1' } }
`;
    const updated = setCodexBaseUrl(input, "https://new.example/v1");
    expect(parseToml(updated)).toMatchObject({
      openai_base_url: "https://new.example/v1",
      model_providers: {
        openai: {
          model_catalog_url: "https://chatgpt.com/backend-api/codex/models",
        },
      },
    });
    expect(updated).not.toContain("https://old.example/v1");
  });

  it.each([
    "model_providers = 2026-12-02",
    "model_providers = { constructor = 2026-12-02 }",
    "model_providers = { other = { base_url = 'https://other.example/v1' } }",
  ])("ignores date values and absent provider keys: %s", (providers) => {
    const input = `model_provider = "constructor"\n${providers}\n`;
    expect(extractCodexBaseUrl(input)).toBeUndefined();
    expect(extractCodexWireApi(input)).toBeUndefined();
  });

  it("reads explicitly defined provider IDs that match JavaScript object keys", () => {
    const input = `model_provider = "constructor"
model_providers = { constructor = { base_url = "https://relay.example/v1", wire_api = "responses" } }
`;
    expect(extractCodexBaseUrl(input)).toBe("https://relay.example/v1");
    expect(extractCodexWireApi(input)).toBe("responses");
  });

  it("recovers a single misplaced base_url from another section", () => {
    const input = [
      'model_provider = "custom"',
      'model = "gpt-5.4"',
      "",
      "[model_providers.custom]",
      'name = "custom"',
      'wire_api = "responses"',
      "",
      "[profiles.default]",
      'approval_policy = "never"',
      'base_url = "https://wrong.example/v1"',
      "",
    ].join("\n");

    expect(extractCodexBaseUrl(input)).toBe("https://wrong.example/v1");

    const output = setCodexBaseUrl(input, "https://fixed.example/v1");

    expect(output).toContain(
      '[model_providers.custom]\nname = "custom"\nwire_api = "responses"\nbase_url = "https://fixed.example/v1"',
    );
    expect(output).not.toContain("https://wrong.example/v1");
    expect(output.match(/base_url\s*=/g)).toHaveLength(1);
  });

  it("does not treat mcp_servers base_url as provider base_url", () => {
    const input = [
      'model_provider = "azure"',
      'model = "gpt-4"',
      "",
      "[model_providers.azure]",
      'name = "Azure OpenAI"',
      'wire_api = "responses"',
      "",
      "[mcp_servers.my_server]",
      'base_url = "http://localhost:8080"',
      "",
    ].join("\n");

    expect(extractCodexBaseUrl(input)).toBeUndefined();

    const output = setCodexBaseUrl(input, "https://new.azure/v1");

    expect(output).toContain(
      '[model_providers.azure]\nname = "Azure OpenAI"\nwire_api = "responses"\nbase_url = "https://new.azure/v1"',
    );
    expect(output).toContain(
      '[mcp_servers.my_server]\nbase_url = "http://localhost:8080"',
    );
  });

  it("reads model only from the top-level config", () => {
    const input = [
      'model_provider = "custom"',
      "",
      "[profiles.default]",
      'model = "profile-model"',
      "",
    ].join("\n");

    expect(extractCodexModelName(input)).toBeUndefined();
  });

  it("handles single-quoted values", () => {
    const input = "base_url = 'https://api.example.com/v1'\nmodel = 'gpt-5'\n";

    expect(extractCodexBaseUrl(input)).toBe("https://api.example.com/v1");
    expect(extractCodexModelName(input)).toBe("gpt-5");
  });

  it("reads, writes, and removes top-level integer metadata fields", () => {
    const input = [
      'model_provider = "custom"',
      'model = "deepseek-v4-flash"',
      "",
      "[model_providers.custom]",
      'name = "DeepSeek"',
      "",
    ].join("\n");

    const withContext = setCodexTopLevelInt(
      input,
      "model_context_window",
      128000,
    );
    const withCompact = setCodexTopLevelInt(
      withContext,
      "model_auto_compact_token_limit",
      90000,
    );

    expect(extractCodexTopLevelInt(withCompact, "model_context_window")).toBe(
      128000,
    );
    expect(
      extractCodexTopLevelInt(withCompact, "model_auto_compact_token_limit"),
    ).toBe(90000);
    expect(withCompact).toMatch(/^model_context_window = 128000$/m);
    expect(withCompact).toMatch(/^model_auto_compact_token_limit = 90000$/m);

    const removed = removeCodexTopLevelField(
      withCompact,
      "model_context_window",
    );

    expect(
      extractCodexTopLevelInt(removed, "model_context_window"),
    ).toBeUndefined();
    expect(removed).toContain("[model_providers.custom]");
  });

  it.each(['"high"', "'high'", "128000"])(
    "removes a top-level scalar %s while preserving comments and nested fields",
    (value) => {
      const input =
        '# Keep this comment\nmodel = "custom"\n' +
        `model_reasoning_effort = ${value} # previous default\n\n` +
        "[model_providers.custom] # Keep this header comment\n" +
        'model_reasoning_effort = "low"\n';
      expect(removeCodexTopLevelField(input, "model_reasoning_effort")).toBe(
        '# Keep this comment\nmodel = "custom"\n\n' +
          "[model_providers.custom] # Keep this header comment\n" +
          'model_reasoning_effort = "low"\n',
      );
    },
  );

  it("does not confuse assignments inside multiline strings with top-level fields", () => {
    const instructions =
      'developer_instructions = """\n' +
      'model_reasoning_effort = "do not remove this text"\n' +
      '[model_providers.fake]\n"""\n';
    const nested = '[model_providers.custom]\nmodel_reasoning_effort = "low"\n';
    expect(
      removeCodexTopLevelField(
        instructions + 'model_reasoning_effort = "high"\n' + nested,
        "model_reasoning_effort",
      ),
    ).toBe(instructions + nested);
    expect(
      removeCodexTopLevelField(instructions + nested, "model_reasoning_effort"),
    ).toBe(instructions + nested);
  });

  it("removes quoted top-level keys but never nested array-table assignments", () => {
    const nested =
      '[[profiles]] # Keep this comment\nmodel_reasoning_effort = "low"\n';
    expect(
      removeCodexTopLevelField(
        '"model_reasoning_effort" = "high"\n' + nested,
        "model_reasoning_effort",
      ),
    ).toBe(nested);
    expect(removeCodexTopLevelField(nested, "model_reasoning_effort")).toBe(
      nested,
    );
  });

  it.each([
    'model_reasoning_effort = "high"\ninvalid = [\n',
    'model_reasoning_effort = """high\ncontinued"""\n',
  ])(
    "preserves invalid drafts and multiline values without guessing",
    (input) => {
      expect(removeCodexTopLevelField(input, "model_reasoning_effort")).toBe(
        input,
      );
    },
  );

  it("matches the literal field name rather than interpreting it as a regex", () => {
    const input = '"custom.field" = "remove"\ncustomXfield = "keep"\n';
    expect(removeCodexTopLevelField(input, "custom.field")).toBe(
      'customXfield = "keep"\n',
    );
  });

  it("adds Goal mode under the top-level features table", () => {
    const input = [
      'model_provider = "custom"',
      'model = "gpt-5.4"',
      "",
      "[model_providers.custom]",
      'name = "custom"',
      "",
    ].join("\n");

    const output = setCodexGoalModeOverride(input, true);

    expect(readCodexGoalModeOverride(output)).toBe(true);
    expect(output).toContain(
      'model = "gpt-5.4"\n\n[features]\ngoals = true\n\n[model_providers.custom]',
    );
  });

  it("clears the Goal mode override without deleting other feature flags", () => {
    const input = [
      'model_provider = "custom"',
      "",
      "[features]",
      "goals = true",
      "experimental_resume = true",
      "",
      "[model_providers.custom]",
      'name = "custom"',
      "",
    ].join("\n");

    const output = setCodexGoalModeOverride(input, null);

    expect(readCodexGoalModeOverride(output)).toBeNull();
    expect(output).toContain("[features]\nexperimental_resume = true");
    expect(output).not.toMatch(/^\s*goals\s*=/m);
  });

  it("removes the features table when clearing the only Goal mode override", () => {
    const input = [
      'model_provider = "custom"',
      "",
      "[features]",
      "goals = true",
      "",
      "[model_providers.custom]",
      'name = "custom"',
      "",
    ].join("\n");

    const output = setCodexGoalModeOverride(input, null);

    expect(readCodexGoalModeOverride(output)).toBeNull();
    expect(output).not.toContain("[features]");
    expect(output).toContain("[model_providers.custom]");
  });

  it("preserves feature-section comments when clearing the Goal mode override", () => {
    const input = [
      'model_provider = "custom"',
      "",
      "[features]",
      "# Keep this note",
      "goals = true",
      "",
      "[model_providers.custom]",
      'name = "custom"',
      "",
    ].join("\n");

    const output = setCodexGoalModeOverride(input, null);

    expect(readCodexGoalModeOverride(output)).toBeNull();
    expect(output).toContain("[features]\n# Keep this note");
    expect(output).not.toMatch(/^\s*goals\s*=/m);
  });

  it.each([
    `features = { goals = false, experimental_resume = true } # Keep`,
    `features = { experimental_resume = true, "goals" = false } # Keep`,
    `features = { experimental_resume = true, "goals" = false, nested = { goals = false } } # Keep`,
    `"features" . 'goals' = false # Keep\nfeatures.experimental_resume = true`,
    `["features"]\n"go\\u0061ls" = false # Keep\nexperimental_resume = true`,
  ])("toggles Goal mode without rewriting sibling flags: %s", (features) => {
    const input = `${features}\n[unrelated]\ngoals = false\n`;
    const enabled = setCodexGoalModeOverride(input, true);
    expect(enabled).toBe(
      input.replace(/(goals['"]?|u0061ls") = false/, "$1 = true"),
    );
    const before = parseToml(input);
    const { goals, ...siblings } = before.features as Record<string, unknown>;
    expect(goals).toBe(false);
    expect(parseToml(enabled)).toEqual({
      ...before,
      features: { ...siblings, goals: true },
    });

    const disabled = setCodexGoalModeOverride(enabled, false);
    expect(disabled).toBe(input);
    expect(readCodexGoalModeOverride(disabled)).toBe(false);

    const inherited = setCodexGoalModeOverride(disabled, null);
    expect(inherited).toContain("# Keep");
    expect(parseToml(inherited)).toEqual({ ...before, features: siblings });
  });

  it.each([
    'features = { note = "a,b } # keep", nested = { goals = false } }',
    "features = {}",
    '"features".experimental_resume = true',
  ])(
    "adds a missing goal using the existing features definition: %s",
    (features) => {
      const input = `${features}\n[unrelated]\ngoals = false\n`;
      const before = parseToml(input);
      expect(readCodexGoalModeOverride(input)).toBeNull();
      for (const override of [true, false]) {
        expect(parseToml(setCodexGoalModeOverride(input, override))).toEqual({
          ...before,
          features: { ...(before.features as object), goals: override },
        });
      }
    },
  );

  it("keeps a byte-order mark while updating the first assignment", () => {
    const input =
      "\uFEFFfeatures.goals = false\r\nfeatures.experimental_resume = true\r\n";
    const enabled = setCodexGoalModeOverride(input, true);
    expect(enabled).toBe(input.replace("false", "true"));
    expect(parseToml(enabled).features).toEqual({
      goals: true,
      experimental_resume: true,
    });
    expect(setCodexGoalModeOverride(enabled, false)).toBe(input);
    expect(setCodexGoalModeOverride(enabled, null)).toBe(
      "\uFEFFfeatures.experimental_resume = true\r\n",
    );
  });

  it("does not edit header and assignment lookalikes in multiline values", () => {
    const input = `note = """\n[features]\ngoals = false\n"""\nfeatures.goals = false\n`;
    expect(setCodexGoalModeOverride(input, true)).toBe(
      input.replace("features.goals = false", "features.goals = true"),
    );
  });

  it.each([
    'features = "invalid feature data"\n',
    "[[features]]\n",
    '[features]\ngoals = "false"\n',
  ])(
    "does not introduce a duplicate table when features has an incompatible shape",
    (input) => {
      expect(readCodexGoalModeOverride(input)).toBeUndefined();
      expect(setCodexGoalModeOverride(input, true)).toBe(input);
      expect(setCodexGoalModeOverride(input, false)).toBe(input);
    },
  );

  it("writes false when no Goal mode override exists even in an empty snippet", () => {
    const output = setCodexGoalModeOverride("", false);
    expect(parseToml(output)).toEqual({ features: { goals: false } });
    expect(readCodexGoalModeOverride(output)).toBe(false);
    expect(setCodexGoalModeOverride(output, null)).toBe("");
  });

  // P3 回归: 不能在 config 没用 bearer token 模式时, 误为它新增一行
  it("updateCodexExperimentalBearerToken leaves config without the token alone", () => {
    const input = [
      'model_provider = "openai"',
      'base_url = "https://api.example.com/v1"',
      "",
    ].join("\n");

    expect(updateCodexExperimentalBearerToken(input, "new-key")).toBe(input);
    expect(updateCodexExperimentalBearerToken(input, "")).toBe(input);
  });

  // P3 回归: bearer 模式下清空 API key 必须真正擦掉 token, 让 pickCodexApiKey 的 fallback 找不到
  it("updateCodexExperimentalBearerToken removes the token line when set to empty", () => {
    const input = [
      'model_provider = "thirdparty"',
      "",
      "[model_providers.thirdparty]",
      'name = "Thirdparty"',
      'base_url = "https://thirdparty.example/v1"',
      'experimental_bearer_token = "old-key"',
      "requires_openai_auth = true",
      "",
    ].join("\n");

    const cleared = updateCodexExperimentalBearerToken(input, "");

    expect(extractCodexExperimentalBearerToken(cleared)).toBeUndefined();
    expect(cleared).toMatch(/requires_openai_auth = true/);
    expect(cleared).toMatch(/base_url = "https:\/\/thirdparty\.example\/v1"/);
  });

  it("updateCodexExperimentalBearerToken replaces the token inside the active model_providers section", () => {
    const input = [
      'model_provider = "thirdparty"',
      "",
      "[model_providers.thirdparty]",
      'experimental_bearer_token = "old-key"',
      "",
    ].join("\n");

    const updated = updateCodexExperimentalBearerToken(input, "new-key");

    expect(extractCodexExperimentalBearerToken(updated)).toBe("new-key");
    expect(updated).not.toMatch(/old-key/);
  });

  it("updateCodexExperimentalBearerToken escapes basic TOML strings and keeps comments", () => {
    const input = [
      'model_provider = "thirdparty"',
      "",
      "[model_providers.thirdparty]",
      'experimental_bearer_token = "old-key" # vendor token',
      "",
    ].join("\n");

    const updated = updateCodexExperimentalBearerToken(input, 'abc"def\\ghi');

    expect(updated).toContain(
      'experimental_bearer_token = "abc\\"def\\\\ghi" # vendor token',
    );
    expect(extractCodexExperimentalBearerToken(updated)).toBe('abc"def\\ghi');
  });

  it("updateCodexExperimentalBearerToken escapes all TOML control characters", () => {
    const input = [
      'model_provider = "thirdparty"',
      "",
      "[model_providers.thirdparty]",
      'experimental_bearer_token = "old-key"',
      "",
    ].join("\n");

    const updated = updateCodexExperimentalBearerToken(
      input,
      "a\u0000b\u0001c\u001fd",
    );

    expect(updated).toContain(
      'experimental_bearer_token = "a\\u0000b\\u0001c\\u001fd"',
    );
    expect(extractCodexExperimentalBearerToken(updated)).toBe(
      "a\u0000b\u0001c\u001fd",
    );
  });

  it("updateCodexExperimentalBearerToken can replace an already escaped basic string", () => {
    const input = [
      'model_provider = "thirdparty"',
      "",
      "[model_providers.thirdparty]",
      'experimental_bearer_token = "old\\"key" # vendor token',
      "",
    ].join("\n");

    const updated = updateCodexExperimentalBearerToken(input, "new-key");

    expect(updated).toContain(
      'experimental_bearer_token = "new-key" # vendor token',
    );
    expect(extractCodexExperimentalBearerToken(updated)).toBe("new-key");
  });

  it("extractCodexExperimentalBearerToken ignores reserved provider tables", () => {
    const input = [
      'model_provider = "openai"',
      'experimental_bearer_token = "top-level-key"',
      "",
      "[model_providers.openai]",
      'experimental_bearer_token = "stale-table-key"',
      "",
    ].join("\n");

    expect(extractCodexExperimentalBearerToken(input)).toBe("top-level-key");
  });

  it("leaves native GCP credentials and protocol alone", () => {
    const config = [
      'model_provider = "gcp"',
      'experimental_bearer_token = "[legacy-redacted]"',
      'model_providers = { gcp = { project_id = "fixture-project", location = "global" } }',
      "",
    ].join("\n");

    expect(setCodexWireApi(config, "responses")).toBe(config);
    expect(setCodexWireApi(config, "chat")).toBe(config);
    expect(setCodexRemoteCompaction(config, true)).toBe(config);
    expect(isCodexRemoteCompactionEnabled(config)).toBe(false);
    expect(extractCodexExperimentalBearerToken(config)).toBeUndefined();
    expect(updateCodexExperimentalBearerToken(config, "[redacted]")).toBe(
      config,
    );
  });

  it("keeps similarly named providers custom", () => {
    const config = [
      'model_provider = "GCP"',
      "[model_providers.GCP]",
      'experimental_bearer_token = "[legacy-redacted]"',
      "",
    ].join("\n");

    const updated = updateCodexExperimentalBearerToken(config, "[redacted]");
    expect(extractCodexExperimentalBearerToken(updated)).toBe("[redacted]");
    expect(setCodexRemoteCompaction(config, true)).toContain('name = "OpenAI"');
    expect(setCodexWireApi(config, "responses")).toContain(
      'wire_api = "responses"',
    );
  });

  it("extractCodexExperimentalBearerToken reads only top-level model_provider", () => {
    const input = [
      'experimental_bearer_token = "top-level-key"',
      "",
      "[profiles.work]",
      'model_provider = "fake"',
      "",
      "[model_providers.fake]",
      'experimental_bearer_token = "wrong-key"',
      "",
    ].join("\n");

    expect(extractCodexExperimentalBearerToken(input)).toBe("top-level-key");
  });
});
