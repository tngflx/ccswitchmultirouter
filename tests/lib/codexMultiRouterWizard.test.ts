import { describe, expect, it } from "vitest";
import type { Provider } from "@/types";
import {
  buildModelCatalogForRoutes,
  readCodexRouting,
} from "@/components/codex/CodexRouterWorkspacePage";
import {
  applyWizardConnectivityApiFormatOverrides,
  buildCodexMultiRouterWizardPlan,
  buildWizardModelCatalog,
  buildWizardRoutesFromSources,
  canContinueAfterConnectivity,
  classifyWizardConnectivityResult,
  collectWizardModelNameCollisions,
  collectWizardRouteAliasSelectionIssues,
  defaultWizardModelSources,
  getWizardConfigIssues,
  getWizardConnectivityProbeModels,
  getWizardModelFetchConfig,
  hasWizardModelCatalog,
  inferCodexOfficialAuth,
  inferWizardApiFormat,
  inferWizardCacheConfig,
  initialWizardCatalogModelOrder,
  isWizardCatalogOnlyModelSource,
  isWizardCodexOAuthSource,
  mergeFetchedModelsIntoWizardProvider,
  readWizardModelCatalog,
  readIncludedWizardModelCatalog,
  readWizardPlanRoutes,
  readWizardProviderBaseUrl,
  resolveWizardModelNameCollisions,
  resolveWizardSourceModelContext,
} from "@/lib/codexMultiRouterWizard";

// 构造最小 Codex provider，测试只关注向导 helper 写入的私有字段。
function provider(overrides: Partial<Provider>): Provider {
  return {
    id: overrides.id ?? "provider",
    name: overrides.name ?? "Provider",
    category: overrides.category,
    settingsConfig: overrides.settingsConfig ?? {},
    meta: overrides.meta,
  };
}

function projectedWizardModels(
  result: ReturnType<typeof buildCodexMultiRouterWizardPlan>,
) {
  return buildModelCatalogForRoutes(
    result.plan,
    readCodexRouting(result.plan)?.routes ?? [],
    new Map(result.sourceProviders.map((source) => [source.id, source])),
  ).models;
}

describe("codexMultiRouterWizard helpers", () => {
  it("keeps the saved owner of overlapping aliases when source inventory order changes", () => {
    const firstRow = "wire--codex-key-first-group";
    const secondRow = "wire--codex-key-second-group";
    const makeSource = (id: string, name: string, model: string) =>
      provider({
        id,
        name,
        settingsConfig: {
          modelCatalog: {
            models: [
              { model, upstreamModel: "wire", apiKeyGroupGenerated: true },
            ],
          },
        },
      });
    const first = makeSource("first", "First", firstRow);
    const second = makeSource("second", "Second", secondRow);
    const sources = [second, first];
    const router = provider({
      id: "router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "router-first",
              targetProviderId: first.id,
              modelSelection: { mode: "include", models: [firstRow] },
              aliases: { Shared: firstRow },
            },
            {
              id: "router-second",
              targetProviderId: second.id,
              modelSelection: { mode: "include", models: [secondRow] },
              aliases: { shared: secondRow },
            },
          ],
          spawnAgentModels: ["Shared", "shared-second"],
        },
      },
    });

    const draft = resolveWizardSourceModelContext(
      sources,
      readWizardPlanRoutes(router),
    );
    const catalogModelOrder = initialWizardCatalogModelOrder(router, sources);
    expect(catalogModelOrder).toEqual(["Shared", "shared-second"]);
    expect(
      draft.sources.flatMap((source) =>
        readWizardModelCatalog(source).map((row) => [
          row.model,
          draft.sourceModelId(source, row),
        ]),
      ),
    ).toEqual([
      ["Shared", firstRow],
      ["shared-second", secondRow],
    ]);

    const saved = buildCodexMultiRouterWizardPlan(sources, sources, router, {
      catalogModelOrder: catalogModelOrder!,
    }).plan;
    expect(readWizardPlanRoutes(saved)).toMatchObject([
      {
        targetProviderId: first.id,
        aliases: { Shared: firstRow },
        modelSelection: { mode: "include", models: [firstRow] },
      },
      {
        targetProviderId: second.id,
        aliases: { "shared-second": secondRow },
        modelSelection: { mode: "include", models: [secondRow] },
      },
    ]);
    expect(saved.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "Shared",
      "shared-second",
    ]);
    expect(initialWizardCatalogModelOrder(saved, sources)).toEqual(
      catalogModelOrder,
    );
  });

  it.each([true, false])(
    "keeps a saved alias with its original group when a public row claims its name (enabled=%s)",
    (enabled) => {
      const group = "wire--codex-key-relay-keys";
      const source = provider({
        id: "relay",
        name: "Relay",
        settingsConfig: {
          modelCatalog: {
            models: [
              {
                model: group,
                upstreamModel: "wire",
                apiKeyGroupGenerated: true,
              },
              { model: "Shared", upstreamModel: "other-wire", enabled },
            ],
          },
        },
      });
      const router = provider({
        id: "router",
        settingsConfig: {
          codexRouting: {
            schemaVersion: 2,
            enabled: true,
            routes: [
              {
                id: "router-relay",
                targetProviderId: source.id,
                modelSelection: { mode: "all" },
                aliases: { shared: group },
              },
            ],
            spawnAgentModels: ["shared"],
          },
        },
      });
      const result = buildCodexMultiRouterWizardPlan(
        [source],
        [source],
        router,
      );
      const [route] = readWizardPlanRoutes(result.plan);
      expect(route.aliases).toEqual({
        "shared-relay": group,
        ...(enabled ? { "Shared-relay-2": "Shared" } : {}),
      });
      expect(result.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
        "shared-relay",
      ]);
      expect(collectWizardRouteAliasSelectionIssues([route], [source])).toEqual(
        [],
      );
    },
  );

  describe("persisted provider format compatibility", () => {
    const endpoint = "https://router.example/v1";
    const secret = "sk-format-matrix";

    it.each([
      ["base_url", { base_url: endpoint }],
      ["baseURL", { baseURL: endpoint }],
      ["baseUrl", { baseUrl: endpoint }],
      [
        "embedded config.toml",
        {
          config: `model_provider = "router"

[model_providers.router]
name = "Router"
base_url = "${endpoint}"
wire_api = "responses"
`,
        },
      ],
    ])("reads the %s URL representation", (_label, settingsConfig) => {
      const source = provider({ settingsConfig });

      expect(readWizardProviderBaseUrl(source)).toBe(endpoint);
    });

    it.each([
      ["blank first alias", { base_url: " ", baseURL: endpoint }],
      ["non-string first alias", { base_url: 42, baseURL: endpoint }],
      ["blank camel alias", { baseUrl: " ", base_url: endpoint }],
    ])(
      "uses the shared first-nonblank URL authority for %s",
      (_label, settingsConfig) => {
        expect(readWizardProviderBaseUrl(provider({ settingsConfig }))).toBe(
          endpoint,
        );
      },
    );

    it.each([
      ["auth.OPENAI_API_KEY", { auth: { OPENAI_API_KEY: secret } }],
      ["apiKey", { apiKey: secret }],
      ["api_key", { api_key: secret }],
      ["experimental_bearer_token", { experimental_bearer_token: secret }],
    ])("builds fetch config from %s", (_label, credentialConfig) => {
      const source = provider({
        settingsConfig: { base_url: endpoint, ...credentialConfig },
      });

      expect(getWizardModelFetchConfig(source)).toMatchObject({
        baseUrl: endpoint,
        apiKey: secret,
      });
      expect(getWizardConfigIssues([source])).toEqual([]);
    });

    it.each([
      ["missing", undefined, []],
      ["empty", [], []],
      ["wrong container type", { model: "not-an-array" }, []],
      ["all malformed", [null, "model", {}, { model: "   " }], []],
      [
        "mixed",
        [
          null,
          "model",
          { model: "first" },
          { model: "hidden", enabled: false },
          { model: "   " },
        ],
        ["first", "hidden"],
      ],
    ])(
      "reads a %s model catalog without inventing entries",
      (_label, models, expected) => {
        const source = provider({
          settingsConfig: {
            modelCatalog:
              models === undefined
                ? undefined
                : Array.isArray(models)
                  ? { models }
                  : models,
          },
        });

        expect(
          readWizardModelCatalog(source).map((model) => model.model),
        ).toEqual(expected);
      },
    );

    it("prefers explicit URL and credential fields when legacy aliases coexist", () => {
      const source = provider({
        settingsConfig: {
          base_url: `${endpoint}/preferred`,
          baseURL: `${endpoint}/secondary`,
          baseUrl: `${endpoint}/tertiary`,
          config: `base_url = "${endpoint}/toml"`,
          auth: { OPENAI_API_KEY: `${secret}-preferred` },
          apiKey: `${secret}-secondary`,
          api_key: `${secret}-tertiary`,
          experimental_bearer_token: `${secret}-legacy`,
        },
      });

      expect(readWizardProviderBaseUrl(source)).toBe(`${endpoint}/preferred`);
      expect(getWizardModelFetchConfig(source)).toMatchObject({
        apiKey: `${secret}-preferred`,
      });
    });
  });

  it("passes only included models to probes, collisions, restored selections and generated plans", () => {
    const source = provider({
      id: "curated",
      name: "Curated",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "kept", upstreamModel: "wire-kept" },
            { model: "hidden", upstreamModel: "wire-hidden", enabled: false },
          ],
          spawnAgentModels: ["hidden", "kept"],
        },
      },
    });
    const hiddenDuplicate = provider({
      id: "other",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "wire-kept", enabled: false }],
        },
      },
    });
    const existingPlan = provider({
      id: "router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "curated-route",
              targetProviderId: source.id,
              modelSelection: {
                mode: "include",
                models: ["wire-kept", "wire-hidden"],
              },
            },
          ],
          spawnAgentModels: ["hidden", "kept"],
        },
      },
    });
    expect(readWizardModelCatalog(source)).toHaveLength(2);
    expect(
      readIncludedWizardModelCatalog(source).map((model) => model.model),
    ).toEqual(["kept"]);
    expect(getWizardConnectivityProbeModels(source)).toEqual(["kept"]);
    expect(collectWizardModelNameCollisions([source, hiddenDuplicate])).toEqual(
      [],
    );
    const resolved = resolveWizardModelNameCollisions([
      source,
      hiddenDuplicate,
    ]);
    expect(readWizardModelCatalog(resolved[0])).toEqual(
      readWizardModelCatalog(source),
    );
    expect(readWizardModelCatalog(resolved[1])).toEqual(
      readWizardModelCatalog(hiddenDuplicate),
    );
    expect(
      initialWizardCatalogModelOrder(existingPlan, [source, hiddenDuplicate]),
    ).toEqual(["kept"]);
    const catalog = buildWizardModelCatalog([source, hiddenDuplicate], {
      spawnAgentModels: ["hidden", "kept"],
    });
    expect(catalog.models.map((model) => model.model)).toEqual(["kept"]);
    expect(catalog.spawnAgentModels).toEqual(["kept"]);
    const result = buildCodexMultiRouterWizardPlan(
      [source, hiddenDuplicate, existingPlan],
      [source, hiddenDuplicate],
      existingPlan,
      {
        catalogModelOrder: ["hidden", "kept"],
        spawnAgentModels: ["hidden", "kept"],
      },
    );
    expect(result.plan.settingsConfig.codexRouting.routes).toEqual([
      expect.objectContaining({
        targetProviderId: source.id,
        aliases: {},
      }),
    ]);
    expect(result.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "kept",
    ]);
    expect(result.sourceProviders.map((source) => source.id)).toEqual([
      "curated",
    ]);
    expect(
      result.sourceProviders[0].settingsConfig.modelCatalog.models,
    ).toEqual([{ model: "kept", upstreamModel: "wire-kept" }]);
    expect(readWizardModelCatalog(source)).toHaveLength(2);
  });

  it("does not resurrect all-excluded providers or sources deselected in model order", () => {
    const excluded = provider({
      id: "excluded",
      settingsConfig: {
        model: "hidden",
        defaultModel: "hidden",
        modelCatalog: { models: [{ model: "hidden", enabled: false }] },
      },
    });
    const selected = provider({
      id: "selected",
      settingsConfig: { modelCatalog: { models: [{ model: "chosen" }] } },
    });
    const deselected = provider({
      id: "deselected",
      settingsConfig: { modelCatalog: { models: [{ model: "not-chosen" }] } },
    });
    expect(hasWizardModelCatalog(excluded)).toBe(false);
    expect(getWizardConnectivityProbeModels(excluded)).toEqual([]);
    expect(buildWizardRoutesFromSources([excluded])).toEqual([]);
    expect(buildWizardModelCatalog([excluded]).models).toEqual([]);
    const result = buildCodexMultiRouterWizardPlan(
      [selected, deselected, excluded],
      [selected, deselected, excluded],
      null,
      { catalogModelOrder: ["chosen"] },
    );
    expect(result.sourceProviders.map((source) => source.id)).toEqual([
      "selected",
    ]);
    expect(
      result.plan.settingsConfig.codexRouting.routes.map(
        (route: { targetProviderId: string }) => route.targetProviderId,
      ),
    ).toEqual(["selected"]);
  });

  it("can expose disabled catalog rows for wizard recovery without routing them", () => {
    const disabled = provider({
      id: "disabled-source",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "kept-for-recovery", enabled: false }],
        },
      },
    });

    expect(buildWizardModelCatalog([disabled]).models).toEqual([]);
    expect(
      buildWizardModelCatalog([disabled], { includeDisabled: true }).models,
    ).toEqual([{ model: "kept-for-recovery", enabled: false }]);
    expect(
      buildCodexMultiRouterWizardPlan([disabled], [disabled], null, {
        catalogModelOrder: ["kept-for-recovery"],
      }).sourceProviders,
    ).toEqual([]);
  });

  it("keeps an active credential alias visible when another source excludes the same name", () => {
    const model = {
      model: "sol--codex-key-relay-astra",
      upstreamModel: "sol",
      apiKeyGroupId: "astra",
    };
    const sources = [
      provider({
        id: "excluded",
        settingsConfig: {
          modelCatalog: { models: [{ ...model, enabled: false }] },
        },
      }),
      provider({
        id: "active",
        settingsConfig: { modelCatalog: { models: [model] } },
      }),
    ];
    expect(
      buildWizardModelCatalog(resolveWizardModelNameCollisions(sources), {
        includeDisabled: true,
      }).models,
    ).toEqual([model]);
  });

  it("keeps exclusions and leaves newly discovered models excluded on a curated refresh", () => {
    const source = provider({
      id: "official",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "kept" }, { model: "hidden", enabled: false }],
          spawnAgentModels: ["hidden", "kept", "new"],
        },
      },
    });
    const refreshed = mergeFetchedModelsIntoWizardProvider(source, [
      { id: "kept", ownedBy: null },
      { id: "hidden", ownedBy: null, contextWindow: 128000 },
      { id: "new", ownedBy: null },
    ]);
    expect(readWizardModelCatalog(refreshed)).toEqual([
      expect.objectContaining({ model: "kept" }),
      expect.objectContaining({
        model: "hidden",
        enabled: false,
        contextWindow: 128000,
      }),
      expect.objectContaining({ model: "new", enabled: false }),
    ]);
    expect(getWizardConnectivityProbeModels(refreshed)).toEqual(["kept"]);
    expect(refreshed.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
      "kept",
    ]);
  });
  it("keeps an existing all-model route in automatic-follow mode", () => {
    const source = provider({
      id: "deepseek",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "deepseek-v4-flash" },
            { model: "deepseek-v4-pro" },
          ],
        },
      },
    });
    const plan = provider({
      id: "router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "deepseek-route",
              enabled: true,
              targetProviderId: source.id,
              modelSelection: { mode: "all" },
              authPolicy: { source: "provider_config" },
            },
          ],
        },
      },
    });

    expect(initialWizardCatalogModelOrder(plan, [source])).toBeNull();
  });

  it("忽略历史目录中的空值和非对象条目，保留有效模型", () => {
    const source = provider({
      settingsConfig: {
        modelCatalog: {
          models: [null, "stale", { model: "  " }, { model: "deepseek-chat" }],
        },
      } as Provider["settingsConfig"],
    });

    expect(readWizardModelCatalog(source)).toEqual([
      { model: "deepseek-chat" },
    ]);
  });

  it("deduplicates default Codex OAuth sources while keeping the best catalog source", () => {
    const sources = defaultWizardModelSources([
      provider({
        id: "default",
        name: "default",
        category: "official",
        meta: { providerType: "codex_oauth" },
      }),
      provider({
        id: "codex-official",
        name: "OpenAI Official",
        category: "official",
        meta: { providerType: "codex_oauth" },
        settingsConfig: {
          modelCatalog: { models: [{ model: "gpt-5.5" }] },
        },
      }),
      provider({
        id: "deepseek",
        name: "DeepSeek",
        settingsConfig: {
          base_url: "https://api.deepseek.com",
          auth: { OPENAI_API_KEY: "sk-test" },
        },
      }),
    ]);

    expect(sources.map((source) => source.id)).toEqual([
      "codex-official",
      "deepseek",
    ]);
  });

  it("keeps Codex OAuth sources for different bound accounts", () => {
    const sources = defaultWizardModelSources([
      provider({
        id: "codex-official-a",
        name: "OpenAI Official A",
        category: "official",
        meta: {
          providerType: "codex_oauth",
          authBinding: { source: "managed_codex_oauth", accountId: "acct-a" },
        },
      }),
      provider({
        id: "codex-official-b",
        name: "OpenAI Official B",
        category: "official",
        meta: {
          providerType: "codex_oauth",
          authBinding: { source: "managed_codex_oauth", accountId: "acct-b" },
        },
      }),
    ]);

    expect(sources.map((source) => source.id)).toEqual([
      "codex-official-a",
      "codex-official-b",
    ]);
  });

  it("preserves curated provider models when wizard refreshes fetched metadata", () => {
    const source = provider({
      id: "curated-source",
      name: "Curated Source",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "kept-alias",
              upstreamModel: "kept-upstream",
              displayName: "Kept",
            },
          ],
          spawnAgentModels: ["kept-alias", "removed-upstream"],
        },
      },
    });

    const refreshed = mergeFetchedModelsIntoWizardProvider(
      source,
      [
        { id: "kept-upstream", ownedBy: null, contextWindow: 262144 },
        { id: "removed-upstream", ownedBy: null, contextWindow: 131072 },
      ],
      { preserveExistingSelection: true },
    );

    expect(refreshed.settingsConfig.modelCatalog.models).toEqual([
      {
        model: "kept-alias",
        upstreamModel: "kept-upstream",
        displayName: "Kept",
        contextWindow: 262144,
      },
      {
        model: "removed-upstream",
        upstreamModel: "removed-upstream",
        displayName: "removed-upstream",
        contextWindow: 131072,
        enabled: false,
      },
    ]);
    expect(refreshed.settingsConfig.modelCatalog.spawnAgentModels).toEqual([
      "kept-alias",
    ]);
  });

  it("initializes an empty provider catalog from fetched models", () => {
    const source = provider({
      id: "empty-source",
      name: "Empty Source",
      settingsConfig: {
        modelCatalog: { models: [] },
      },
    });

    const refreshed = mergeFetchedModelsIntoWizardProvider(
      source,
      [
        { id: "first-model", ownedBy: null, contextWindow: 128000 },
        { id: "second-model", ownedBy: null },
      ],
      { preserveExistingSelection: true },
    );

    expect(
      refreshed.settingsConfig.modelCatalog.models.map(
        (model: { model: string }) => model.model,
      ),
    ).toEqual(["first-model", "second-model"]);
  });

  it("projects an unprobed Sublyx model into matching isolated groups", () => {
    const source = provider({
      id: "sublyx",
      name: "Sublyx",
      settingsConfig: {
        modelCatalog: { models: [] },
        codexApiKeyGroupMode: "isolated",
        codexApiKeyGroups: [
          { id: "astra", apiKeys: ["fixture"], prefixes: ["gpt-"] },
          { id: "nova", apiKeys: ["fixture"], models: ["different-model"] },
        ],
      },
    });

    const refreshed = mergeFetchedModelsIntoWizardProvider(source, [
      {
        id: "gpt-fresh",
        ownedBy: null,
        protocolCapability: {
          schemaVersion: 1,
          source: "provider_api",
          baseUrl: "https://relay.example/v1",
          upstreamModel: "gpt-fresh",
          supportedEndpoints: ["openai_responses"],
        },
      },
    ]);
    const models = readIncludedWizardModelCatalog(refreshed);

    expect(models.map((row) => row.model)).toEqual([
      "gpt-fresh",
      "gpt-fresh--codex-key-sublyx-astra",
    ]);
    expect(models[1]).toMatchObject({
      upstreamModel: "gpt-fresh",
      apiKeyGroupId: "astra",
    });
    expect(models[1]).not.toHaveProperty("reasoning");
    expect(models[0]).toHaveProperty("protocolCapability");
    expect(models[1]).not.toHaveProperty("protocolCapability");
  });

  it("treats a refresh through the provider key as partial for legacy groups", () => {
    const oldAlias = {
      model: "gpt-old--ccg-astra",
      upstreamModel: "gpt-old",
      contextWindow: 64000,
      enabled: false,
    };
    const source = provider({
      name: "Renamed Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-old" }, oldAlias, { model: "gpt-group-only" }],
        },
        codex_api_key_group_mode: "isolated",
        codex_api_key_groups: [
          { id: "astra", api_keys: ["fixture"], prefixes: ["gpt-"] },
        ],
      },
    });

    const refreshed = mergeFetchedModelsIntoWizardProvider(source, [
      { id: "gpt-old", ownedBy: null, contextWindow: 128000 },
      { id: "gpt-fresh", ownedBy: null },
    ]);

    expect(readWizardModelCatalog(refreshed)).toEqual([
      expect.objectContaining({ model: "gpt-old", contextWindow: 128000 }),
      oldAlias,
      { model: "gpt-group-only" },
      expect.objectContaining({ model: "gpt-fresh", enabled: false }),
      expect.objectContaining({
        model: "gpt-group-only--codex-key-renamed-relay-astra",
        upstreamModel: "gpt-group-only",
        apiKeyGroupId: "astra",
      }),
      expect.objectContaining({
        model: "gpt-fresh--codex-key-renamed-relay-astra",
        apiKeyGroupId: "astra",
        enabled: false,
      }),
    ]);
  });

  it("preserves fetched official image capability in provider catalog", () => {
    const source = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [] },
      },
    });

    const refreshed = mergeFetchedModelsIntoWizardProvider(
      source,
      [
        {
          id: "gpt-5.6-sol",
          ownedBy: "Codex",
          contextWindow: 272000,
          inputModalities: ["text", "image"],
          supportsImage: true,
        },
      ],
      { preserveExistingSelection: true },
    );

    expect(refreshed.settingsConfig.modelCatalog.models).toEqual([
      {
        model: "gpt-5.6-sol",
        upstreamModel: "gpt-5.6-sol",
        displayName: "gpt-5.6-sol",
        contextWindow: 272000,
        inputModalities: ["text", "image"],
        input_modalities: ["text", "image"],
        supportsImage: true,
        supports_image: true,
      },
    ]);
  });

  it("preserves independent generated API-key-group aliases that share one upstream model", () => {
    const grouped = provider({
      id: "grouped-source",
      name: "Grouped Source",
      settingsConfig: {
        codexApiKeyGroups: [
          { id: "a", apiKeys: ["key-a"], models: ["wire"] },
          { id: "b", apiKeys: ["key-b"], models: ["wire"] },
        ],
        modelCatalog: {
          models: [
            {
              model: "wire--ccg-a",
              upstreamModel: "wire",
              apiKeyGroupId: "a",
              apiKeyGroupGenerated: true,
            },
            {
              model: "wire--ccg-b",
              upstreamModel: "wire",
              apiKeyGroupId: "b",
              apiKeyGroupGenerated: true,
            },
          ],
        },
      },
    });
    const result = buildCodexMultiRouterWizardPlan([grouped], [grouped], null);
    const route = result.plan.settingsConfig.codexRouting.routes[0];
    // Public row IDs already distinguish the groups; mapping both aliases to
    // the shared wire would fan each alias out over both credential groups.
    expect(route.aliases).toEqual({});
    expect(projectedWizardModels(result)).toEqual([
      expect.objectContaining({
        model: "wire--ccg-a",
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
      expect.objectContaining({
        model: "wire--ccg-b",
        upstreamModel: "wire",
        apiKeyGroupId: "b",
      }),
    ]);
    expect(route.modelSelection).toEqual({ mode: "all" });
    expect(
      result.sourceProviders[0].settingsConfig.modelCatalog.models,
    ).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          model: "wire--ccg-a",
          upstreamModel: "wire",
          apiKeyGroupId: "a",
        }),
        expect.objectContaining({
          model: "wire--ccg-b",
          upstreamModel: "wire",
          apiKeyGroupId: "b",
        }),
      ]),
    );
  });

  it("keeps a single generated API-key-group selection closed instead of widening to its wire siblings", () => {
    const grouped = provider({
      id: "grouped-source",
      name: "Grouped Source",
      settingsConfig: {
        modelCatalog: {
          models: [
            {
              model: "wire--ccg-a",
              upstreamModel: "wire",
              apiKeyGroupId: "a",
              apiKeyGroupGenerated: true,
            },
            {
              model: "wire--ccg-b",
              upstreamModel: "wire",
              apiKeyGroupId: "b",
              apiKeyGroupGenerated: true,
            },
          ],
        },
      },
    });
    const result = buildCodexMultiRouterWizardPlan([grouped], [grouped], null, {
      catalogModelOrder: ["wire--ccg-a"],
      spawnAgentModels: ["wire--ccg-a", "wire--ccg-b"],
    });
    const route = result.plan.settingsConfig.codexRouting.routes[0];
    expect(route.modelSelection).toEqual({
      mode: "include",
      models: ["wire--ccg-a"],
    });
    expect(
      result.sourceProviders[0].settingsConfig.modelCatalog.models,
    ).toEqual([
      expect.objectContaining({
        model: "wire--ccg-a",
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
    ]);
    expect(result.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "wire--ccg-a",
    ]);
    expect(route.aliases).toEqual({});
    expect(projectedWizardModels(result)).toEqual([
      expect.objectContaining({
        model: "wire--ccg-a",
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
    ]);
  });

  it("targets the original public group row when a collision alias is selected", () => {
    const models = ["a", "b"].map((group) => ({
      model: `wire--ccg-${group}`,
      upstreamModel: "wire",
      apiKeyGroupId: group,
      apiKeyGroupGenerated: true,
    }));
    const first = provider({
      id: "first",
      name: "First Source",
      settingsConfig: { modelCatalog: { models } },
    });
    const second = provider({
      id: "second",
      name: "Second Source",
      settingsConfig: { modelCatalog: { models } },
    });
    const visible = "wire--ccg-a-first-source";
    const result = buildCodexMultiRouterWizardPlan(
      [first, second],
      [first, second],
      null,
      {
        catalogModelOrder: [visible],
        spawnAgentModels: [visible, "wire--ccg-b-first-source"],
      },
    );
    const routes = result.plan.settingsConfig.codexRouting.routes;
    expect(routes).toEqual([
      expect.objectContaining({
        targetProviderId: "first",
        modelSelection: { mode: "include", models: ["wire--ccg-a"] },
        aliases: { [visible]: "wire--ccg-a" },
      }),
    ]);
    expect(
      collectWizardRouteAliasSelectionIssues(routes, result.sourceProviders),
    ).toEqual([]);
    expect(result.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      visible,
    ]);
    expect(projectedWizardModels(result)).toEqual([
      expect.objectContaining({
        model: visible,
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
    ]);
    expect(readWizardModelCatalog(result.sourceProviders[0])).toEqual([
      models[0],
    ]);
  });

  it("restores original public group selections after collision aliases are saved across providers", () => {
    const models = ["a", "b"].map((group) => ({
      model: `wire--ccg-${group}`,
      upstreamModel: "wire",
      apiKeyGroupId: group,
      apiKeyGroupGenerated: true,
    }));
    const sources = ["First", "Second"].map((name) =>
      provider({
        id: name.toLowerCase(),
        name: `${name} Source`,
        settingsConfig: { modelCatalog: { models } },
      }),
    );
    const selected = ["wire--ccg-a-first-source", "wire--ccg-a-second-source"];
    const saved = buildCodexMultiRouterWizardPlan(sources, sources, null, {
      catalogModelOrder: selected,
      spawnAgentModels: selected,
    });
    expect(
      saved.plan.settingsConfig.codexRouting.routes.map(
        (route: { modelSelection: unknown }) => route.modelSelection,
      ),
    ).toEqual([
      { mode: "include", models: ["wire--ccg-a"] },
      { mode: "include", models: ["wire--ccg-a"] },
    ]);
    const restored = initialWizardCatalogModelOrder(saved.plan, sources);
    expect(restored).toEqual(selected);
    const rebuilt = buildCodexMultiRouterWizardPlan(
      [...sources, saved.plan],
      sources,
      saved.plan,
      { catalogModelOrder: restored ?? undefined },
    );
    expect(rebuilt.plan.settingsConfig.codexRouting.routes).toEqual(
      saved.plan.settingsConfig.codexRouting.routes,
    );
    expect(projectedWizardModels(rebuilt)).toEqual([
      expect.objectContaining({
        model: selected[0],
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
      expect.objectContaining({
        model: selected[1],
        upstreamModel: "wire",
        apiKeyGroupId: "a",
      }),
    ]);
    expect(rebuilt.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual(
      selected,
    );
  });

  it.each(["wire--codex-key-shared-relay-astra", "wire--ccg-astra"])(
    "keeps colliding %s aliases attached to their own provider rows on save and reopen",
    (publicId) => {
      const preferred = `${publicId}-shared-relay`;
      const first = {
        model: publicId,
        upstreamModel: "wire",
        apiKeyGroupId: "astra",
        apiKeyGroupGenerated: true,
      };
      const second = {
        ...first,
        model: publicId.toUpperCase(),
        apiKeyGroupId: "nova",
      };
      const reserved = [
        { ...first, model: preferred, apiKeyGroupId: "astra-shared-relay" },
        { ...first, model: `${preferred}-2`, apiKeyGroupId: "astra-extra" },
      ];
      const sources = [
        provider({
          id: "first",
          name: "Shared Relay",
          settingsConfig: {
            modelCatalog: {
              models: [
                first,
                { model: "unselected" },
                { model: `${preferred}-3`, enabled: false },
              ],
            },
          },
        }),
        provider({
          id: "second",
          name: "Shared Relay",
          settingsConfig: { modelCatalog: { models: [second] } },
        }),
        provider({
          id: "reserved",
          name: "Other Relay",
          settingsConfig: { modelCatalog: { models: reserved } },
        }),
      ];
      const firstAlias = `${preferred}-4`;
      const secondAlias = `${second.model}-shared-relay-5`;
      const selected = [
        firstAlias,
        secondAlias,
        ...reserved.map((row) => row.model),
      ];
      expect(
        buildWizardModelCatalog(
          resolveWizardModelNameCollisions(sources),
        ).models.map((row) => row.model),
      ).toEqual([
        firstAlias,
        "unselected",
        secondAlias,
        ...reserved.map((row) => row.model),
      ]);

      const saved = buildCodexMultiRouterWizardPlan(sources, sources, null, {
        catalogModelOrder: selected,
        spawnAgentModels: selected,
      });
      const routes = saved.plan.settingsConfig.codexRouting.routes;
      expect(routes).toEqual([
        expect.objectContaining({
          targetProviderId: "first",
          modelSelection: { mode: "include", models: [first.model] },
          aliases: { [firstAlias]: first.model },
        }),
        expect.objectContaining({
          targetProviderId: "second",
          aliases: { [secondAlias]: second.model },
        }),
        expect.objectContaining({ targetProviderId: "reserved", aliases: {} }),
      ]);
      expect(
        collectWizardRouteAliasSelectionIssues(routes, saved.sourceProviders),
      ).toEqual([]);
      expect(saved.sourceProviders.map(readWizardModelCatalog)).toEqual([
        [first],
        [second],
        reserved,
      ]);

      const restored = initialWizardCatalogModelOrder(saved.plan, sources);
      expect(restored).toEqual(selected);
      const reopened = buildCodexMultiRouterWizardPlan(
        [...sources, saved.plan],
        sources,
        saved.plan,
        { catalogModelOrder: restored ?? undefined },
      );
      expect(reopened.plan.settingsConfig.codexRouting.routes).toEqual(routes);
      expect(projectedWizardModels(reopened)).toEqual(
        [first, second, ...reserved].map((row, index) =>
          expect.objectContaining({
            model: selected[index],
            upstreamModel: "wire",
            apiKeyGroupId: row.apiKeyGroupId,
          }),
        ),
      );
    },
  );

  it("writes only the canonical catalog and keeps ordinary shared-wire public row selections closed", () => {
    const first = { model: "public-a", upstreamModel: "wire" };
    const source = provider({
      settingsConfig: {
        modelCatalog: {
          models: [first, { model: "public-b", upstreamModel: "wire" }],
        },
        model_catalog: { models: [{ model: "stale-legacy" }] },
      },
    });
    const snapshot = JSON.stringify(source);
    const result = buildCodexMultiRouterWizardPlan([source], [source], null, {
      catalogModelOrder: ["public-a"],
      spawnAgentModels: ["public-a", "public-b", "stale-legacy"],
    });
    expect(result.sourceProviders[0].settingsConfig).not.toHaveProperty(
      "model_catalog",
    );
    expect(readWizardModelCatalog(result.sourceProviders[0])).toEqual([first]);
    expect(result.plan.settingsConfig.codexRouting.routes).toEqual([
      expect.objectContaining({
        modelSelection: { mode: "include", models: ["public-a"] },
        aliases: {},
      }),
    ]);
    expect(result.plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "public-a",
    ]);
    expect(projectedWizardModels(result)).toEqual([
      expect.objectContaining(first),
    ]);
    expect(JSON.stringify(source)).toBe(snapshot);
  });

  it("aliases third-party duplicate models while preserving upstreamModel", () => {
    const official = provider({
      id: "openai-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });
    const relay = provider({
      id: "relay-main",
      name: "Relay",
      category: "aggregator",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    const [, resolvedRelay] = resolveWizardModelNameCollisions([
      official,
      relay,
    ]);

    expect(resolvedRelay.settingsConfig.modelCatalog.models[0]).toMatchObject({
      model: "gpt-5.5-relay",
      upstreamModel: "gpt-5.5",
    });
  });

  it("adds provider-name suffixes to every third-party duplicate when no official source exists", () => {
    const relayA = provider({
      id: "3ecd52c8-random",
      name: "Yansd666 GPT",
      category: "aggregator",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });
    const relayB = provider({
      id: "relay-b",
      name: "Codex Relay",
      category: "aggregator",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    const [resolvedA, resolvedB] = resolveWizardModelNameCollisions([
      relayA,
      relayB,
    ]);

    expect(resolvedA.settingsConfig.modelCatalog.models[0]).toMatchObject({
      model: "gpt-5.5-yansd666-gpt",
      upstreamModel: "gpt-5.5",
    });
    expect(resolvedB.settingsConfig.modelCatalog.models[0]).toMatchObject({
      model: "gpt-5.5-codex-relay",
      upstreamModel: "gpt-5.5",
    });
  });

  it("does not treat OpenAI-compatible third-party relays as official sources", () => {
    const official = provider({
      id: "openai",
      name: "OpenAI",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });
    const compatibleRelay = provider({
      id: "openai-compatible-relay",
      name: "OpenAI Compatible Relay",
      category: "aggregator",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    const [, resolvedRelay] = resolveWizardModelNameCollisions([
      official,
      compatibleRelay,
    ]);

    expect(resolvedRelay.settingsConfig.modelCatalog.models[0]).toMatchObject({
      model: "gpt-5.5-openai-compatible-relay",
      upstreamModel: "gpt-5.5",
    });
  });

  it("uses native Responses routes for official OpenAI GPT/O models even when legacy metadata says chat", () => {
    const openaiBackup = provider({
      id: "openai-official-backup",
      name: "OpenAI Official Backup",
      category: "official",
      meta: { apiFormat: "openai_chat" },
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    expect(inferWizardApiFormat(openaiBackup)).toBe("openai_responses");
  });

  it("stores protocol probe results on the canonical provider model", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      category: "aggregator",
      meta: { apiFormat: "openai_chat" },
      settingsConfig: {
        apiFormat: "openai_chat",
        modelCatalog: {
          models: [
            { model: "gpt-5.5", upstreamModel: "gpt-5.5" },
            { model: "qwen3.8", upstreamModel: "qwen3.8" },
          ],
        },
      },
    });

    const [resolvedRelay] = applyWizardConnectivityApiFormatOverrides(
      [relay],
      [
        {
          providerId: "relay",
          providerName: "Relay",
          model: "gpt-5.5",
          status: "pass",
          canContinue: true,
          detail: "直接 /v1/responses 探测通过。",
        },
        {
          providerId: "relay",
          providerName: "Relay",
          model: "qwen3.8",
          status: "warn",
          canContinue: true,
          recommendedApiFormat: "openai_chat",
          detail: "Responses 不可用，Chat Completions 可用。",
        },
      ],
    );

    expect(resolvedRelay.settingsConfig.modelCatalog.models).toEqual([
      expect.objectContaining({
        model: "gpt-5.5",
        apiFormat: "openai_responses",
      }),
      expect.objectContaining({ model: "qwen3.8", apiFormat: "openai_chat" }),
    ]);
    expect(inferWizardApiFormat(resolvedRelay)).toBe("openai_chat");
    expect(buildWizardRoutesFromSources([resolvedRelay])[0]).toMatchObject({
      targetProviderId: "relay",
      modelSelection: { mode: "all" },
    });
    expect(buildWizardRoutesFromSources([resolvedRelay])[0]).not.toHaveProperty(
      "upstream",
    );
  });

  it("keeps stale chat metadata when Responses probes warn or fail", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      category: "aggregator",
      meta: { apiFormat: "openai_chat" },
      settingsConfig: {
        apiFormat: "openai_chat",
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    const [resolvedRelay] = applyWizardConnectivityApiFormatOverrides(
      [relay],
      [
        {
          providerId: "relay",
          providerName: "Relay",
          model: "gpt-5.5",
          status: "warn",
          canContinue: true,
          detail: "直接 /v1/responses 失败，保留 Chat Completions。",
        },
      ],
    );

    expect(inferWizardApiFormat(resolvedRelay)).toBe("openai_chat");
  });

  it("keeps manually selected chat format when both protocol probes pass", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      category: "aggregator",
      meta: { apiFormat: "openai_chat", apiFormatSource: "manual" },
      settingsConfig: {
        apiFormat: "openai_chat",
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    const [resolvedRelay] = applyWizardConnectivityApiFormatOverrides(
      [relay],
      [
        {
          providerId: "relay",
          providerName: "Relay",
          model: "gpt-5.5",
          status: "pass",
          canContinue: true,
          recommendedApiFormat: "openai_responses",
          detail: "Responses 和 Chat Completions 的基础请求都可用。",
        },
      ],
    );

    expect(inferWizardApiFormat(resolvedRelay)).toBe("openai_chat");
    expect(buildWizardRoutesFromSources([resolvedRelay])[0]).not.toHaveProperty(
      "upstream",
    );
  });

  it("groups generated routes by provider and infers common model prefixes", () => {
    const openai = provider({
      id: "openai",
      name: "OpenAI",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }, { model: "o4-mini" }] },
      },
    });
    const deepseek = provider({
      id: "deepseek",
      name: "DeepSeek",
      settingsConfig: {
        modelCatalog: { models: [{ model: "deepseek-chat" }] },
      },
    });
    const qwen = provider({
      id: "qwen-local",
      name: "Qwen Local",
      settingsConfig: {
        modelCatalog: { models: [{ model: "qwen3-coder" }] },
      },
    });

    const routes = buildWizardRoutesFromSources([openai, deepseek, qwen]);

    expect(routes).toHaveLength(3);
    expect(routes[0].matchPrefixes).toEqual(
      expect.arrayContaining(["gpt", "o"]),
    );
    expect(routes[1].matchPrefixes).toContain("deepseek");
    expect(routes[2].matchPrefixes).toContain("qwen");
    expect(routes.map((route) => route.targetProviderId)).toEqual([
      "openai",
      "deepseek",
      "qwen-local",
    ]);
    expect(routes.every((route) => !("capabilities" in route))).toBe(true);
  });

  it("keeps OpenAI cache parameters off automatic-prefix providers", () => {
    const deepseek = provider({
      id: "deepseek",
      name: "DeepSeek",
      meta: { promptCacheKey: "do-not-forward-to-deepseek" },
      settingsConfig: {
        modelCatalog: { models: [{ model: "deepseek-chat" }] },
      },
    });

    expect(inferWizardCacheConfig(deepseek)).toEqual({
      cacheMode: "deepseek_context_cache",
      usageFields: [
        "usage.prompt_cache_hit_tokens",
        "usage.prompt_cache_miss_tokens",
      ],
    });
  });

  it("builds a schema v2 plan whose routes inherit the provider catalog", () => {
    const deepseek = provider({
      id: "deepseek",
      name: "DeepSeek",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "deepseek-chat", upstreamModel: "deepseek-chat" }],
        },
      },
    });
    const qwen = provider({
      id: "qwen",
      name: "Qwen",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "qwen3-coder", upstreamModel: "qwen3-coder" }],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [deepseek, qwen],
      [deepseek, qwen],
    );
    expect(plan.settingsConfig.codexRouting.schemaVersion).toBe(2);
    expect(plan.settingsConfig.codexRouting.routes).toHaveLength(2);
    expect(plan.settingsConfig.codexRouting.routes).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          targetProviderId: "deepseek",
          modelSelection: { mode: "all" },
        }),
        expect.objectContaining({
          targetProviderId: "qwen",
          modelSelection: { mode: "all" },
        }),
      ]),
    );
    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(plan.settingsConfig.base_url).toBe("http://127.0.0.1:15721/v1");
  });

  it("does not copy provider model capabilities into a schema v2 route", () => {
    const reasoning = {
      supported: true as const,
      supportedEfforts: ["low", "high"] as const,
      defaultEffort: "high" as const,
      disableAllowed: false,
      upstream: {
        format: "string" as const,
        parameter: "reasoning_effort",
      },
      source: "builtin" as const,
    };
    const step = provider({
      id: "step",
      name: "StepFun",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "step-3.5-flash", reasoning }],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan([step], [step]);

    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(plan.settingsConfig.codexRouting.routes[0]).not.toHaveProperty(
      "capabilities",
    );
    expect(step.settingsConfig.modelCatalog.models[0].reasoning).toEqual(
      reasoning,
    );
  });

  it("applies wizard plan name, final catalog order, and spawn agent order", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "model-a", upstreamModel: "model-a" },
            { model: "model-b", upstreamModel: "model-b" },
            { model: "model-c", upstreamModel: "model-c" },
          ],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan([relay], [relay], null, {
      planName: "Work MultiRouter",
      catalogModelOrder: ["model-c", "model-a"],
      spawnAgentModels: ["model-a", "model-c", "model-b"],
    });

    expect(plan.name).toBe("Work MultiRouter");
    expect(plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(plan.settingsConfig.codexRouting.spawnAgentModels).toEqual([
      "model-a",
      "model-c",
    ]);
    expect(plan.settingsConfig.codexRouting.routes[0].modelSelection).toEqual({
      mode: "include",
      models: ["model-c", "model-a"],
    });
  });

  it("persists hosted tool switches on the wizard plan", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "model-a", upstreamModel: "model-a" }],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan([relay], [relay], null, {
      planName: "Hosted Tools Router",
      hostedTools: {
        webSearch: { enabled: false },
        imageGeneration: { enabled: true },
      },
    });

    expect(plan.settingsConfig.hostedTools).toEqual({
      webSearch: { enabled: false },
      imageGeneration: { enabled: true },
    });
  });

  it("reports config issues only for sources without fetch config or model catalog", () => {
    const incomplete = provider({
      id: "empty-relay",
      name: "Empty Relay",
      settingsConfig: {},
    });
    const catalogOnly = provider({
      id: "manual-catalog",
      name: "Manual Catalog",
      settingsConfig: {
        modelCatalog: { models: [{ model: "manual-model" }] },
      },
    });

    const issues = getWizardConfigIssues([incomplete, catalogOnly]);

    expect(issues).toEqual([
      {
        providerId: "empty-relay",
        providerName: "Empty Relay",
        reason:
          "Base URL/API key is missing, and no modelCatalog is available.",
      },
    ]);
  });

  it("treats official Codex sources as managed OAuth instead of API-key model fetch sources", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        base_url: "https://relay.example.com/v1",
        auth: { OPENAI_API_KEY: "sk-polluted" },
        modelCatalog: {
          models: [{ model: "gpt-5.6-sol", contextWindow: 372000 }],
        },
      },
      meta: {
        authBinding: {
          source: "managed_codex_oauth",
          authProvider: "codex_oauth",
          accountId: "acct_123",
        },
      },
    });

    expect(isWizardCodexOAuthSource(official)).toBe(true);
    expect(getWizardModelFetchConfig(official)).toBeNull();
    expect(getWizardConfigIssues([official])).toEqual([]);

    const [route] = buildWizardRoutesFromSources([official]);
    expect(route.modelSelection).toEqual({ mode: "all" });
    expect(route).not.toHaveProperty("authPolicy");
  });

  it("uses the current Codex login for the built-in official seed", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        auth: {},
        config: "",
        modelCatalog: { models: [{ model: "gpt-5.6" }] },
      },
    });

    const [route] = buildWizardRoutesFromSources([official]);
    expect(route).not.toHaveProperty("authPolicy");
  });

  it("does not persist an account-pool choice on the Router or official route", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        auth: {},
        modelCatalog: { models: [{ model: "gpt-5.6" }] },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [official],
      [official],
      null,
    );

    expect(plan.settingsConfig.codexRouting.schemaVersion).toBe(2);
    expect(
      plan.settingsConfig.codexRouting.routes[0].authPolicy,
    ).toBeUndefined();
  });

  it("keeps fixed OAuth ownership out of the setup wizard route", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        auth: {},
        modelCatalog: { models: [{ model: "gpt-5.6" }] },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [official],
      [official],
      null,
    );

    expect(
      plan.settingsConfig.codexRouting.routes[0].authPolicy,
    ).toBeUndefined();
  });

  it("restores the setup wizard auth choice from schema v2 authPolicy", () => {
    expect(
      inferCodexOfficialAuth({
        schemaVersion: 2,
        routes: [
          {
            id: "official",
            targetProviderId: "codex-official",
            modelSelection: { mode: "all" },
            authPolicy: {
              source: "managed_codex_oauth",
              accountId: "acct-saved",
            },
          },
        ],
      }),
    ).toEqual({ mode: "managed_oauth", accountId: "acct-saved" });

    expect(
      inferCodexOfficialAuth({
        schemaVersion: 2,
        routes: [
          {
            id: "official",
            targetProviderId: "codex-official",
            modelSelection: { mode: "all" },
            authPolicy: { source: "account_pool" },
          },
        ],
      }),
    ).toEqual({ mode: "account_pool" });
  });

  it("replaces schema v2 Router-owned OAuth with a Provider reference when editing", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        auth: {},
        modelCatalog: { models: [{ model: "gpt-5.6" }] },
      },
    });
    const existingPlan = provider({
      id: "router-v2",
      name: "Router V2",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "official",
              targetProviderId: official.id,
              modelSelection: { mode: "all" },
              authPolicy: {
                source: "managed_codex_oauth",
                accountId: "acct-saved",
              },
            },
          ],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [official, existingPlan],
      [official],
      existingPlan,
    );

    expect(
      plan.settingsConfig.codexRouting.routes[0].authPolicy,
    ).toBeUndefined();
  });

  it("infers legacy auth for migration but does not copy it into a rebuilt Router", () => {
    const official = provider({
      id: "codex-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.6" }] },
      },
    });
    const legacyPlan = provider({
      id: "legacy-router",
      name: "Legacy Router",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          routes: [
            {
              id: "official",
              targetProviderId: "codex-official",
              match: { models: ["gpt-5.6"] },
              upstream: {
                apiFormat: "openai_responses",
                auth: {
                  source: "managed_codex_oauth",
                  authProvider: "codex_oauth",
                  accountId: "acct-legacy",
                },
              },
            },
          ],
        },
      },
    });

    expect(
      inferCodexOfficialAuth(legacyPlan.settingsConfig.codexRouting),
    ).toEqual({ mode: "managed_oauth", accountId: "acct-legacy" });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [official, legacyPlan],
      [official],
      legacyPlan,
    );
    expect(plan.settingsConfig.codexRouting).not.toHaveProperty("officialAuth");
    expect(
      plan.settingsConfig.codexRouting.routes[0].authPolicy,
    ).toBeUndefined();
  });

  it("uses the inference API Key as AgentPlan model-fetch fallback when AK/SK is missing", () => {
    const agentPlan = provider({
      id: "ark-agentplan",
      name: "火山Agentplan",
      settingsConfig: {
        auth: { OPENAI_API_KEY: "sk-volc" },
        config:
          'model_provider = "custom"\n[model_providers.custom]\nbase_url = "https://ark.cn-beijing.volces.com/api/coding/v3"\n',
        modelCatalog: { models: [{ model: "ark-code-latest" }] },
      },
      meta: { partnerPromotionKey: "volcengine_agentplan" },
    });

    expect(isWizardCatalogOnlyModelSource(agentPlan)).toBe(false);
    expect(getWizardModelFetchConfig(agentPlan)).toMatchObject({
      baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
      apiKey: "sk-volc",
    });
    expect(getWizardConfigIssues([agentPlan])).toEqual([]);
  });

  it("adds Volcengine OpenAPI model list action when AgentPlan AK/SK exists", () => {
    const agentPlan = provider({
      id: "ark-agentplan",
      name: "火山Agentplan",
      settingsConfig: {
        auth: { OPENAI_API_KEY: "sk-volc" },
        config:
          'model_provider = "custom"\n[model_providers.custom]\nbase_url = "https://ark.cn-beijing.volces.com/api/coding/v3"\n',
      },
      meta: {
        partnerPromotionKey: "volcengine_agentplan",
        usage_script: {
          enabled: true,
          language: "javascript",
          code: "",
          accessKeyId: "AKLTtest",
          secretAccessKey: "secret",
        },
      },
    });

    expect(isWizardCatalogOnlyModelSource(agentPlan)).toBe(false);
    expect(getWizardModelFetchConfig(agentPlan)).toMatchObject({
      baseUrl: "https://ark.cn-beijing.volces.com/api/coding/v3",
      apiKey: "sk-volc",
      volcengineModelListAction: "ListArkAgentPlanModel",
      volcengineAccessKeyId: "AKLTtest",
      volcengineSecretAccessKey: "secret",
    });
    expect(getWizardConfigIssues([agentPlan])).toEqual([]);
  });

  it("requires a model catalog or online credential for AgentPlan sources", () => {
    const agentPlan = provider({
      id: "ark-agentplan",
      name: "火山Agentplan",
      settingsConfig: {
        base_url: "https://ark.cn-beijing.volces.com/api/coding/v3",
        auth: { OPENAI_API_KEY: "" },
      },
      meta: { partnerPromotionKey: "volcengine_agentplan" },
    });

    expect(getWizardConfigIssues([agentPlan])).toEqual([
      {
        providerId: "ark-agentplan",
        providerName: "火山Agentplan",
        reason:
          "The current plan has no inference API key or model-list credentials, and no usable modelCatalog.",
      },
    ]);
  });

  it("collects duplicate upstream model collisions for state machine review", () => {
    const official = provider({
      id: "openai-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });
    const relay = provider({
      id: "relay",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "relay-gpt-5.5", upstreamModel: "gpt-5.5" }],
        },
      },
    });

    expect(collectWizardModelNameCollisions([official, relay])).toEqual([
      {
        upstreamModel: "gpt-5.5",
        providerIds: ["openai-official", "relay"],
        canonicalProviderIds: ["openai-official"],
      },
    ]);
  });

  it("stores canonical include models when a visible collision alias is selected", () => {
    const official = provider({
      id: "openai-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    });
    const relay = provider({
      id: "relay",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "gpt-5.5" }, { model: "relay-only" }],
        },
      },
    });

    const { plan } = buildCodexMultiRouterWizardPlan(
      [official, relay],
      [official, relay],
      null,
      { catalogModelOrder: ["gpt-5.5-relay"] },
    );

    expect(plan.settingsConfig.codexRouting.routes).toEqual([
      expect.objectContaining({
        targetProviderId: "relay",
        modelSelection: { mode: "include", models: ["gpt-5.5"] },
        aliases: { "gpt-5.5-relay": "gpt-5.5" },
      }),
    ]);
  });

  it("keeps a materialized route alias stable after the provider is renamed", () => {
    const official = provider({
      id: "openai-official",
      name: "OpenAI Official",
      category: "official",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    });
    const renamedRelay = provider({
      id: "relay",
      name: "Renamed Relay",
      settingsConfig: {
        modelCatalog: { models: [{ model: "gpt-5.5" }] },
      },
    });
    const existingPlan = provider({
      id: "router",
      name: "Router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [
            {
              id: "router-relay",
              label: "Old Relay",
              enabled: true,
              targetProviderId: "relay",
              modelSelection: { mode: "include", models: ["gpt-5.5"] },
              matchPrefixes: [],
              aliases: { "gpt-5.5-relay": "gpt-5.5" },
            },
          ],
        },
      },
    });

    const { plan, sourceProviders } = buildCodexMultiRouterWizardPlan(
      [official, renamedRelay, existingPlan],
      [official, renamedRelay],
      existingPlan,
    );

    expect(
      plan.settingsConfig.codexRouting.routes.find(
        (route: { targetProviderId?: string }) =>
          route.targetProviderId === "relay",
      ),
    ).toEqual(
      expect.objectContaining({
        targetProviderId: "relay",
        aliases: { "gpt-5.5-relay": "gpt-5.5" },
      }),
    );
    expect(sourceProviders[1].settingsConfig.modelCatalog.models).toEqual([
      { model: "gpt-5.5" },
    ]);
  });

  it("reports aliases whose canonical target is no longer selected", () => {
    const relay = provider({
      id: "relay",
      name: "Relay",
      settingsConfig: {
        modelCatalog: {
          models: [{ model: "kept" }, { model: "removed" }],
        },
      },
    });
    const route = {
      id: "relay-route",
      label: "relay-route",
      targetProviderId: "relay",
      modelSelection: { mode: "include" as const, models: ["kept"] },
      aliases: { "removed-alias": "removed" },
    };

    expect(collectWizardRouteAliasSelectionIssues([route], [relay])).toEqual([
      expect.objectContaining({
        routeId: "relay-route",
        alias: "removed-alias",
        canonicalModel: "removed",
        routeLabel: "Relay",
      }),
    ]);
  });

  it("treats failed direct Responses probes as blocking for native Responses providers", () => {
    const responsesProvider = provider({
      id: "responses",
      name: "Responses Provider",
      meta: { apiFormat: "openai_responses" },
    });

    const result = classifyWizardConnectivityResult({
      provider: responsesProvider,
      model: "gpt-5.5",
      ok: false,
      detail: "HTTP 404",
    });

    expect(result.status).toBe("fail");
    expect(result.canContinue).toBe(false);
    expect(canContinueAfterConnectivity([result])).toBe(false);
  });

  it("allows failed direct Responses probes as warnings for Chat Completions providers", () => {
    const chatProvider = provider({
      id: "chat",
      name: "Chat Provider",
      meta: { apiFormat: "openai_chat" },
    });

    const result = classifyWizardConnectivityResult({
      provider: chatProvider,
      model: "deepseek-chat",
      ok: false,
      detail: "HTTP 404",
    });

    expect(result.status).toBe("warn");
    expect(result.canContinue).toBe(true);
    expect(canContinueAfterConnectivity([result])).toBe(true);
  });

  it("keeps DeepSeek model protocol overrides on provider models instead of splitting routes", () => {
    const deepseek = provider({
      id: "codex-deepseek",
      name: "DeepSeek",
      meta: { apiFormat: "openai_responses" },
      settingsConfig: {
        modelCatalog: {
          models: [
            { model: "deepseek-v4-flash", apiFormat: "openai_responses" },
            { model: "deepseek-v4-pro", apiFormat: "openai_chat" },
          ],
        },
      },
    });

    const routes = buildWizardRoutesFromSources([deepseek]);

    expect(routes).toHaveLength(1);
    expect(routes[0]).toMatchObject({
      id: "router-codex-deepseek",
      targetProviderId: "codex-deepseek",
      modelSelection: { mode: "all" },
    });
    expect(routes[0]).not.toHaveProperty("upstream");
    expect(routes[0]).not.toHaveProperty("capabilities");
  });
});

describe("wizard Sub-Agent provider ownership", () => {
  const wire = "shared-model";
  const relayAlias = "shared-model-old-relay";
  const profile = {
    model: relayAlias,
    enabled: true,
    questionnaire: {
      taskStrengths: ["testing"],
      optimization: "quality",
      writeScope: "bounded_changes",
      preference: "preferred",
    },
    reasoning: { policy: "fixed", effort: "high" },
    overrides: { roleName: "relay-reviewer" },
  };
  const unrelated = { model: "removed-unrelated", enabled: false };

  function sources(relayModels = [{ model: wire }]) {
    return [
      provider({
        id: "canonical-owner",
        name: "Canonical Owner",
        category: "official",
        settingsConfig: { modelCatalog: { models: [{ model: wire }] } },
      }),
      provider({
        id: "relay-owner",
        name: "Renamed Relay",
        settingsConfig: { modelCatalog: { models: relayModels } },
      }),
    ];
  }

  function existing(target = wire) {
    return provider({
      id: "router-owned-profiles",
      name: "Router",
      settingsConfig: {
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          subagentVersion: "v2",
          routes: [
            {
              id: "canonical-route",
              enabled: true,
              targetProviderId: "canonical-owner",
              modelSelection: { mode: "all" },
              aliases: {},
            },
            {
              id: "relay-route",
              enabled: true,
              targetProviderId: "relay-owner",
              modelSelection: { mode: "include", models: [target] },
              aliases: { [relayAlias]: target },
            },
          ],
          subagentV2: {
            schemaVersion: 2,
            selectionPolicy: "balanced",
            profiles: { [relayAlias]: profile, unrelated },
          },
          spawnAgentModels: [relayAlias],
        },
      },
    });
  }

  it("keeps both exact public candidates when an official model shares the relay alias's wire identity", () => {
    const providers = sources();
    providers[1].settingsConfig.modelCatalog.models = [
      {
        model: relayAlias,
        upstreamModel: wire,
      },
    ];
    const plan = existing();
    const result = buildCodexMultiRouterWizardPlan(
      [...providers, plan],
      providers,
      plan,
      { spawnAgentModels: [wire, relayAlias] },
    );
    const routing = result.plan.settingsConfig.codexRouting;
    expect(
      routing.routes.find(
        (route: { targetProviderId: string }) =>
          route.targetProviderId === "canonical-owner",
      ).aliases,
    ).toEqual({});
    expect(
      routing.routes.find(
        (route: { targetProviderId: string }) =>
          route.targetProviderId === "relay-owner",
      ).aliases,
    ).toEqual({});
    expect(projectedWizardModels(result).map((model) => model.model)).toEqual([
      wire,
      relayAlias,
    ]);
    expect(routing.spawnAgentModels).toEqual([wire, relayAlias]);
    expect(routing.subagentV2.profiles).toEqual({
      [relayAlias]: profile,
      unrelated,
    });
  });

  it("does not accept a generated draft alias after a persisted route alias replaces its visible name", () => {
    const providers = sources();
    const plan = existing();
    const generatedDraftAlias = `${wire}-renamed-relay`;
    const result = buildCodexMultiRouterWizardPlan(
      [...providers, plan],
      providers,
      plan,
      { spawnAgentModels: [generatedDraftAlias, relayAlias] },
    );
    const routing = result.plan.settingsConfig.codexRouting;
    expect(
      routing.routes.find(
        (route: { targetProviderId: string }) =>
          route.targetProviderId === "relay-owner",
      ).aliases,
    ).toEqual({ [relayAlias]: wire });
    expect(routing.spawnAgentModels).toEqual([relayAlias]);
    expect(projectedWizardModels(result).map((model) => model.model)).toEqual([
      wire,
      relayAlias,
    ]);
    expect(routing.subagentV2.profiles).toEqual({
      [relayAlias]: profile,
      unrelated,
    });
  });

  it("does not select an unmaterialized bare wire shared by two aliased providers", () => {
    const providers = sources();
    providers[0] = {
      ...providers[0],
      name: "First Relay",
      category: "custom",
      settingsConfig: {
        modelCatalog: { models: [{ model: wire }] },
      },
    };
    const result = buildCodexMultiRouterWizardPlan(providers, providers, null, {
      spawnAgentModels: [wire],
    });
    const routing = result.plan.settingsConfig.codexRouting;
    expect(
      routing.routes.map((route: { aliases: Record<string, string> }) =>
        Object.keys(route.aliases),
      ),
    ).toEqual([[`${wire}-first-relay`], [`${wire}-renamed-relay`]]);
    expect(routing.spawnAgentModels).toEqual([]);
  });

  it("keeps a stable relay profile and candidate on its current route alias, not the first owner's shared wire", () => {
    const providers = sources();
    const plan = existing();
    const snapshot = JSON.stringify({ providers, plan });
    const result = buildCodexMultiRouterWizardPlan(
      [...providers, plan],
      providers,
      plan,
    );
    const routing = result.plan.settingsConfig.codexRouting;
    expect(
      routing.routes.find(
        (route: { targetProviderId: string }) =>
          route.targetProviderId === "relay-owner",
      ).aliases,
    ).toEqual({ [relayAlias]: wire });
    expect(routing.subagentV2.profiles).toEqual({
      [relayAlias]: profile,
      unrelated,
    });
    expect(routing.spawnAgentModels).toEqual([relayAlias]);
    expect(result.plan.settingsConfig).not.toHaveProperty("modelCatalog");
    expect(JSON.stringify({ providers, plan })).toBe(snapshot);
  });

  it("fails closed for a renamed source model instead of borrowing another wire owner", () => {
    const providers = sources();
    providers[1].settingsConfig.modelCatalog.models = [
      {
        model: "renamed-public",
        upstreamModel: wire,
        aliases: ["previous-public"],
      },
    ];
    const plan = existing("previous-public");
    const result = buildCodexMultiRouterWizardPlan(
      [...providers, plan],
      providers,
      plan,
    );
    const routing = result.plan.settingsConfig.codexRouting;
    const nextAlias = `${wire}-renamed-relay`;
    expect(
      routing.routes.find(
        (route: { targetProviderId: string }) =>
          route.targetProviderId === "relay-owner",
      ).aliases,
    ).toEqual({ [nextAlias]: "renamed-public" });
    expect(routing.subagentV2.profiles).toEqual({
      [relayAlias]: profile,
      unrelated,
    });
    expect(routing.spawnAgentModels).toEqual([]);
  });

  it.each(["removed", "excluded", "unselected"] as const)(
    "does not reassign a %s relay profile or candidate to another provider with the same wire",
    (kind) => {
      const providers = sources();
      if (kind === "removed")
        providers[1].settingsConfig.modelCatalog.models = [];
      if (kind === "excluded")
        providers[1].settingsConfig.modelCatalog.models = [
          { model: wire, enabled: false },
        ];
      const plan = existing();
      const result = buildCodexMultiRouterWizardPlan(
        [...providers, plan],
        providers,
        plan,
        kind === "unselected" ? { catalogModelOrder: [wire] } : {},
      );
      const routing = result.plan.settingsConfig.codexRouting;
      expect(
        routing.routes.map(
          (route: { targetProviderId: string }) => route.targetProviderId,
        ),
      ).toEqual(["canonical-owner"]);
      expect(routing.subagentV2.profiles).toEqual({
        [relayAlias]: profile,
        unrelated,
      });
      expect(routing.spawnAgentModels).toEqual([]);
    },
  );
});
