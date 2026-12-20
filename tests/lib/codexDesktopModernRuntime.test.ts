import { readFileSync } from "node:fs";
import path from "node:path";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";

const resources = path.resolve(
  process.cwd(),
  "src-tauri/src/resources/codex_desktop",
);
const resource = (name: string) =>
  readFileSync(path.join(resources, name), "utf8");
const renderer = resource("renderer_runtime.js");
const patchKey = "__ccSwitchCodexAppCompatibilityV9";
const runtimeFingerprint = "modern-runtime-regression";
const provider = "codex_model_router_v2";
const allEfforts = ["low", "medium", "high", "xhigh", "max", "ultra"];
const nativeVisibleEfforts = allEfforts.slice(0, 4);
const entryUrl = "https://codex.test/assets/348410.fixture.js";
const rawModels = {
  data: [
    {
      model: "sol",
      supportedReasoningEfforts: allEfforts.map((reasoningEffort) => ({
        reasoningEffort,
        description: reasoningEffort,
      })),
    },
  ],
};
type RuntimeCatalog = {
  modelProvider: string;
  catalogAvailable: boolean;
  catalogRevision?: string;
  defaultModel?: string;
  modelNames: string[];
  models: {
    model: string;
    displayName?: string;
    supported_reasoning_levels: (
      string | { effort: string; description: string }
    )[];
    supportedReasoningEfforts?: (typeof rawModels.data)[number]["supportedReasoningEfforts"];
    default_reasoning_level?: string;
    defaultReasoningEffort?: string;
  }[];
};
const payload = (): RuntimeCatalog => ({
  modelProvider: provider,
  catalogAvailable: true,
  modelNames: ["sol"],
  models: [{ model: "sol", supported_reasoning_levels: [...allEfforts] }],
});
const nativeSelect = (raw: typeof rawModels) => {
  const models = raw.data.map((model) => ({
    ...model,
    supportedReasoningEfforts: model.supportedReasoningEfforts.filter((level) =>
      nativeVisibleEfforts.includes(level.reasoningEffort),
    ),
  }));
  return {
    models,
    defaultModel: models[0],
    hasModelSupportingMaxReasoningEffort: raw.data.some((model) =>
      model.supportedReasoningEfforts.some(
        (level) => level.reasoningEffort === "max",
      ),
    ),
    hasModelSupportingUltraReasoningEffort: false,
  };
};
type PickerData = ReturnType<typeof nativeSelect>;
type RuntimeState = {
  collectCodexShutdownActivity?: (
    input:
      | string[]
      | {
          recoveryThreadIds: string[];
          handoffToken: string;
        },
  ) => Promise<{ complete: boolean; revision: string; handoffToken?: string }>;
  releaseCodexShutdownHandoff?: (token: string) => boolean;
  appServerClients?: unknown[];
  appServerPatchInstalled?: boolean;
  scopedAppServerScopeScan?: { status?: string; reason?: string } | null;
  reasoningQueryCaches?: Map<object, { dispose?: () => void }>;
  reasoningObserverPrototypes?: Map<object, { dispose: () => void }>;
  readCodexModelPickerDiagnostics?: () => Record<string, unknown>;
  startCodexContinuation?: (
    threadId: string,
    recoveryId: string,
    model: string,
    observedAtMs: number,
    turnId: string,
  ) => unknown;
  confirmCodexContinuation?: (recoveryId: string) => unknown;
  commitCodexContinuation?: (recoveryId: string) => unknown;
  readCodexContinuationJob?: (recoveryId: string) => unknown;
  collectCodexNativeUsageLimitCandidates?: () => Promise<{
    candidates: unknown[];
    complete: boolean;
  } | null>;
  [key: string]: unknown;
};
const assembleRuntime = (
  catalog: RuntimeCatalog,
  fingerprint = runtimeFingerprint,
  recoveryOnly = false,
) => {
  const fragments: Record<string, string> = {
    CATALOG_PAYLOAD_SELECTION: "catalog_payload_selection.js",
    MODEL_PICKER_RELEASE: "model_picker_release.js",
    QUERY_CACHE_LIFECYCLE: "model_picker_cache_lifecycle.js",
    MODEL_PATCH: "model_picker_core.js",
    NATIVE_BOOLEAN_REASONING: "native_boolean_reasoning.js",
    GUARDIAN_V2_PATCH: "guardian_v2_compatibility.js",
    REQUEST_NORMALIZATION: "app_server_request_normalization.js",
    HISTORY_LINEAGE_HYDRATION: "history_lineage_hydration.js",
    MODULE_CLIENT_DISCOVERY: "client_discovery.js",
    WEBPACK_DISCOVERY: "webpack_discovery.js",
    NATIVE_REASONING_VISIBILITY: "native_reasoning_visibility.js",
    MODEL_PICKER_DIAGNOSTICS: "model_picker_diagnostics.js",
    REQUEST_HEALTH_WARNING: "request_health_warning.js",
    SUMMARY_HANDOFF: "summary_handoff.js",
    CODEX_CONTINUATION: "continuation.js",
    OWNER_REMOTE_VIEW: "owner_remote_view.js",
    NATIVE_USAGE_LIMIT_OBSERVER: "native_usage_limit_observer.js",
    APP_SERVER_MODEL_LIST_SCOPE: "app_server_model_list_scope.js",
  };
  let script = renderer;
  for (const [slot, filename] of Object.entries(fragments)) {
    const marker = `/*__CCSWITCH_${slot}_CORE__*/`;
    if (!script.includes(marker))
      throw new Error(
        `The production renderer resource slot is missing: ${slot}`,
      );
    script = script.replace(marker, () => resource(filename));
  }
  const unfilledSlot = script.match(/\/\*__CCSWITCH_(\w+)_CORE__\*\//)?.[1];
  if (unfilledSlot)
    throw new Error(
      `The test renderer resource slot is unfilled: ${unfilledSlot}`,
    );
  return (
    script
      .replace("__CCSWITCH_CATALOG_PAYLOAD__", JSON.stringify(catalog))
      .replace("__CCSWITCH_CATALOG_RELEASED__", "false")
      .replace("__CCSWITCH_RECOVERY_ONLY__", String(recoveryOnly))
      .replace("__CCSWITCH_PATCH_KEY__", JSON.stringify(patchKey))
      .replace(
        "__CCSWITCH_RENDERER_RUNTIME_FINGERPRINT__",
        JSON.stringify(fingerprint),
      )
      .replace("__CCSWITCH_REQUEST_HEALTH_SUPPRESSED__", "true")
      .replace(
        "__CCSWITCH_TERMINAL_ERROR_POLICY__",
        readFileSync(
          path.resolve(
            process.cwd(),
            "src-tauri/src/proxy/providers/terminal_error_policy.json",
          ),
          "utf8",
        ),
      )
      // The only test seam replaces the browser import transport. Discovery,
      // cache binding, projection, and lifecycle run the production resources.
      .replace(/import\(url\)/g, "importModule(url)")
  );
};
const createHarness = (
  moduleNamespace: object,
  options: {
    reactScope?: object;
    reactContainer?: HTMLElement;
    additionalReactScopes?: object[];
    scripts?: { src: string; type: string }[];
    performanceEntries?: string[];
    fetchSources?: Record<string, string>;
    catalog?: RuntimeCatalog;
    moduleNamespaces?: Record<string, object>;
    importError?: boolean;
    importPending?: boolean;
    numericImport?: Promise<object>;
    runtimeFingerprint?: string;
    recoveryOnly?: boolean;
    useRealTimeouts?: boolean;
    state?: RuntimeState;
  } = {},
) => {
  const state: RuntimeState = options.state ?? {};
  const window = {
    [patchKey]: state,
    location: {
      href: "https://codex.test/index.html",
      origin: "https://codex.test",
    },
    dispatchEvent: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    ...(options.reactScope
      ? {
          __codexRoot: {
            _internalRoot: {
              current: {
                dependencies: {
                  first: options.reactScope,
                  ...Object.fromEntries(
                    (options.additionalReactScopes ?? []).map(
                      (scope, index) => [`scope${index}`, scope],
                    ),
                  ),
                },
              },
            },
          },
        }
      : {}),
  };
  const scripts = options.scripts ?? [{ src: entryUrl, type: "module" }];
  const document = {
    scripts,
    baseURI: "https://codex.test/index.html",
    body: options.reactContainer ?? null,
    documentElement: null,
    getElementById: () => null,
    querySelectorAll: () => [],
  };
  const importModule = vi.fn(async (url: string) => {
    if (options.importPending) return await new Promise(() => {});
    if (options.importError)
      throw new Error("Fixture numeric entry import unavailable");
    if (url === entryUrl && options.numericImport) return options.numericImport;
    const configuredNamespace = options.moduleNamespaces?.[url];
    if (configuredNamespace) return configuredNamespace;
    if (url !== entryUrl)
      throw new Error("The adapter must not import guessed or foreign bundles");
    return moduleNamespace;
  });
  const fetch = vi.fn(async (_url: string) => ({
    ok: true,
    text: async () => options.fetchSources?.[_url] ?? "",
  }));
  const performanceEntries = options.performanceEntries ?? [];
  const storage = new Map<string, string>();
  const localStorage = {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  };
  let heartbeat: (() => void) | undefined;
  const setInterval = vi.fn((callback: () => void) => {
    heartbeat = callback;
    return 1;
  });
  const run = new Function(
    "window",
    "document",
    "location",
    "performance",
    "localStorage",
    "fetch",
    "importModule",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    "globalThis",
    `return ${assembleRuntime(options.catalog ?? payload(), options.runtimeFingerprint ?? runtimeFingerprint, options.recoveryOnly)}`,
  );
  const useRealTimeouts = options.recoveryOnly || options.useRealTimeouts;
  const execute = async () => {
    const result = await run(
      window,
      document,
      window.location,
      {
        now: () => 0,
        getEntriesByType: () => performanceEntries.map((name) => ({ name })),
      },
      localStorage,
      fetch,
      importModule,
      setInterval,
      () => {},
      useRealTimeouts
        ? setTimeout
        : (callback: () => void) => {
            callback();
            return 1;
          },
      useRealTimeouts ? clearTimeout : () => {},
      { crypto: globalThis.crypto },
    );
    // Module/scope discovery intentionally must not block installation. Let
    // its bounded async work settle, then exercise the installed heartbeat.
    for (let index = 0; index < 128; index += 1) await Promise.resolve();
    heartbeat?.();
    for (let index = 0; index < 128; index += 1) await Promise.resolve();
    return result;
  };
  return {
    state,
    execute,
    tick: async () => {
      heartbeat?.();
      for (let index = 0; index < 128; index += 1) await Promise.resolve();
    },
    importModule,
    fetch,
    window,
    setInterval,
    pulse: () => heartbeat?.(),
    replaceReactRoot: (scope: object) => {
      if (!window.__codexRoot) throw new Error("The fixture has no React root");
      window.__codexRoot._internalRoot.current = {
        dependencies: { first: scope },
      };
    },
    dispose: () => {
      if (state.reactRootObserver instanceof MutationObserver)
        state.reactRootObserver.disconnect();
      for (const entry of state.reasoningObserverPrototypes?.values() ?? [])
        entry.dispose();
      for (const entry of state.reasoningQueryCaches?.values() ?? [])
        entry.dispose?.();
    },
  };
};
const createPicker = (
  client: QueryClient,
  host = "local",
  providerTail: string | unknown[] = provider,
  pickerRawModels: typeof rawModels = rawModels,
) => {
  const queryKey = [
    "models",
    "list",
    host,
    "chatgpt",
    100,
    ...(typeof providerTail === "string" ? [providerTail] : providerTail),
  ];
  client.setQueryData(queryKey, pickerRawModels);
  const observer = new QueryObserver(client, {
    queryKey,
    enabled: false,
    select: nativeSelect,
  });
  const unsubscribe = observer.subscribe(() => {});
  return {
    observer,
    data: () => observer.getCurrentResult().data as PickerData,
    efforts: () =>
      observer
        .getCurrentResult()
        .data?.models[0].supportedReasoningEfforts.map(
          (level) => level.reasoningEffort,
        ),
    dispose: () => {
      unsubscribe();
      observer.destroy();
    },
  };
};
const createWebpackNamespace = (exports: object) => {
  const requireModule = vi.fn(() => {
    throw new Error("Initialized-cache discovery must never require a module");
  });
  const factory = vi.fn(() => {
    throw new Error("Discovery must never execute a module factory");
  });
  const cache = { fixture: { id: "fixture", loaded: true, exports } } as Record<
    string,
    { id: string; loaded: boolean; exports: object }
  >;
  const factories: Record<string, Function> = { uninitialized: factory };
  Object.assign(requireModule, {
    c: cache,
    m: factories,
  });
  return {
    namespace: { __webpack_require__: requireModule },
    requireModule,
    factory,
    factories,
    cache,
  };
};

const createNativeVisibilityFixture = (
  client: QueryClient,
  enabled = new Set(nativeVisibleEfforts),
) => {
  const resolve = vi.fn(() => {
    throw new Error(
      "The native atom must only be read through its owner scope",
    );
  });
  const atom = { scope: {}, resolve };
  const get = vi.fn((key: object) => {
    if (key !== atom) throw new Error("Unknown native atom");
    return enabled;
  });
  const set = vi.fn();
  const watch = vi.fn();
  const scope = {
    chain: {},
    node: { queryClient: client },
    queryClient: client,
    get,
    set,
    watch,
  };
  const webpack = createWebpackNamespace({ pickerClient: client });
  webpack.cache.Q3tq = {
    id: "Q3tq",
    loaded: true,
    exports: { pN: atom },
  };
  return { enabled, resolve, atom, get, set, watch, scope, webpack };
};

const installNativeVisibilityProvider = (
  webpack: ReturnType<typeof createWebpackNamespace>,
  token: object,
  {
    firstExport = "K",
    chain = "B",
    renderedChain = chain,
  }: { firstExport?: string; chain?: string; renderedChain?: string } = {},
) => {
  const factory = new Function(
    `return (function(e,t,n){n.d(t,{FU:()=>${firstExport},Ui:()=>en,un:()=>j.u});function en({children:e,pendingRetainedScopes:t,scope:n,value:i}){let r=(0,G.useContext)(${chain}),o=(0,G.useContext)(H),a=null==n.parent?void 0:r.get(n.parent.id);let A=$(n),T=(0,X.jsx)(A,{value:c.current.chain,children:e});return(0,X.jsx)(${renderedChain}.Provider,{value:c.current.chain,children:T})}})`,
  )();
  webpack.factories.Q3tq = new Function(
    `return (function(e,t,n){var r=n("Q840"),c=n("OWtl");let _=(0,r.un)(c.u,()=>{});n.d(t,{},{pN:_})})`,
  )();
  webpack.factories.Q840 = factory;
  const exports: { Ui?: Function } = {};
  factory(undefined, exports, {
    d: (target: object, getters: Record<string, () => unknown>) => {
      for (const [key, get] of Object.entries(getters)) {
        Object.defineProperty(target, key, { get, enumerable: true });
      }
    },
  });
  webpack.cache.Q840 = { id: "Q840", loaded: true, exports };
  webpack.cache.OWtl = {
    id: "OWtl",
    loaded: true,
    exports: Object.defineProperty({}, "u", { value: token, enumerable: true }),
  };
  return exports.Ui;
};
const nativeVisible = (
  picker: ReturnType<typeof createPicker>,
  enabled: Set<string>,
) =>
  picker
    .data()
    .models[0].supportedReasoningEfforts.filter((level) =>
      enabled.has(level.reasoningEffort),
    )
    .map((level) => level.reasoningEffort);
describe("Codex Desktop current numeric-bundle runtime integration", () => {
  it.each([
    ["previous bundle", { firstExport: "K", chain: "B" }],
    ["current bundle", { firstExport: "z", chain: "V" }],
  ] as const)(
    "publishes only initialized same-runtime visibility providers and refreshes ambiguous bindings (%s)",
    async (_bundle, signature) => {
      const client = new QueryClient();
      const native = createNativeVisibilityFixture(client);
      const token = Object.assign(native.atom.scope, {
        __scopeBrand: "AppScope",
        id: Symbol(),
        parent: undefined as object | undefined,
      });
      const provider = installNativeVisibilityProvider(
        native.webpack,
        token,
        signature,
      );
      const other = createWebpackNamespace({});
      const secondEntryUrl = "https://codex.test/assets/348411.fixture.js";
      const harness = createHarness(native.webpack.namespace, {
        scripts: [
          { src: entryUrl, type: "module" },
          { src: secondEntryUrl, type: "module" },
        ],
        moduleNamespaces: { [secondEntryUrl]: other.namespace },
      });
      const readBinding = () =>
        (
          harness.state.nativeReasoningVisibilityProviders as Map<
            object,
            unknown
          >
        )?.get(native.atom);
      const rescan = async () => {
        harness.state.webpackPickerDiscoveryRetryAt = 0;
        harness.pulse();
        await harness.tick();
      };
      try {
        await harness.execute();
        expect(provider).toBeTypeOf("function");
        expect(readBinding()).toBe(provider);

        token.parent = {};
        await rescan();
        expect(readBinding()).toBeNull();
        token.parent = undefined;
        await rescan();
        expect(readBinding()).toBe(provider);

        other.cache.Q3tq = native.webpack.cache.Q3tq;
        const foreignProvider = installNativeVisibilityProvider(
          other,
          token,
          signature,
        );
        expect(foreignProvider).not.toBe(provider);
        await rescan();
        expect(readBinding()).toBeNull();

        delete other.cache.Q3tq;
        const trustedGetter = Object.getOwnPropertyDescriptor(
          native.webpack.cache.Q840.exports,
          "Ui",
        )?.get;
        native.webpack.cache.Q840.exports = Object.defineProperty({}, "Ui", {
          get: trustedGetter,
          configurable: true,
          enumerable: true,
        });
        await rescan();
        expect(readBinding()).toBeNull();

        const foreignGetter = vi.fn(() => foreignProvider);
        native.webpack.cache.Q840.exports = Object.defineProperty({}, "Ui", {
          get: foreignGetter,
          enumerable: true,
        });
        await rescan();
        expect(readBinding()).toBeNull();
        expect(foreignGetter).not.toHaveBeenCalled();

        delete native.webpack.cache.Q840;
        await rescan();
        expect(readBinding()).toBeNull();
        expect(native.webpack.requireModule).not.toHaveBeenCalled();
        expect(other.requireModule).not.toHaveBeenCalled();
      } finally {
        harness.dispose();
        client.clear();
      }
    },
  );

  it.each([
    { firstExport: "z", chain: "B" },
    { firstExport: "z", chain: "V", renderedChain: "B" },
    { firstExport: "K", chain: "V" },
  ])(
    "keeps native visibility fail-closed for a mixed provider signature (%j)",
    async (signature) => {
      const client = new QueryClient();
      const native = createNativeVisibilityFixture(client);
      const token = Object.assign(native.atom.scope, {
        __scopeBrand: "AppScope",
        id: Symbol(),
        parent: undefined,
      });
      const provider = installNativeVisibilityProvider(
        native.webpack,
        token,
        signature,
      );
      const harness = createHarness(native.webpack.namespace);
      try {
        await harness.execute();
        expect(provider).toBeTypeOf("function");
        expect(harness.state.nativeReasoningVisibilityRequired).toBe(true);
        expect(harness.state.nativeReasoningVisibilityAtoms).toEqual([
          native.atom,
        ]);
        expect(
          (
            harness.state.nativeReasoningVisibilityProviders as Map<
              object,
              unknown
            >
          ).get(native.atom),
        ).toBeNull();
        expect(native.webpack.requireModule).not.toHaveBeenCalled();
        expect(native.webpack.factory).not.toHaveBeenCalled();
      } finally {
        harness.dispose();
        client.clear();
      }
    },
  );

  it.each([
    ["a new committed revision", "commit-a", "commit-b", "Sol"],
    ["changed fallback metadata", "commit-a", "commit-a", "Fallback Sol"],
    ["changed legacy metadata", undefined, undefined, "Legacy Sol"],
  ])(
    "projects pending App Server responses from the current catalog after %s",
    async (_case, initialRevision, revisedRevision, displayName) => {
      const catalog: RuntimeCatalog = {
        ...payload(),
        catalogRevision: initialRevision,
        defaultModel: "sol",
        modelNames: ["first", "sol"],
        models: [
          { model: "first", supported_reasoning_levels: [] },
          { ...payload().models[0], displayName: "Sol" },
        ],
      };
      const newCatalog: RuntimeCatalog = {
        ...catalog,
        catalogRevision: revisedRevision,
        models: [catalog.models[0], { ...catalog.models[1], displayName }],
      };
      const queryClient = new QueryClient();
      const modelResult = () => ({
        data: [{ model: "sol", upstreamMetadata: "original upstream" }],
        defaultModel: { model: "sol", upstreamMetadata: "original default" },
        default_model: "retired",
      });
      let completeOldRequest!: (result: ReturnType<typeof modelResult>) => void;
      const pendingOldRequest = new Promise<ReturnType<typeof modelResult>>(
        (resolve) => (completeOldRequest = resolve),
      );
      function sendRequest(
        method: "model/list",
      ): Promise<ReturnType<typeof modelResult>>;
      function sendRequest(method: string): Promise<object>;
      function sendRequest(method: string): Promise<object> {
        if (method === "model/list") return pendingOldRequest;
        return Promise.resolve({});
      }
      const rpc = Object.assign(function rpc() {}, {
        sendRequest,
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      });
      Object.setPrototypeOf(rpc, {
        dup() {},
        onRpcBroken() {},
        map() {},
        toString: () => "[object RpcStub]",
      });
      const rpcClient = { hostId: "local", rpc };
      const atomScope = {};
      const atom = { scope: atomScope };
      const managerToken = {};
      const manager = { forHost: (_host: string) => rpc };
      const scope = {
        scope: atomScope,
        chain: {},
        queryClient,
        get(token: unknown) {
          return token === managerToken
            ? manager
            : { status: "ready", client: rpcClient };
        },
        set() {},
        watch() {},
        node: { queryClient, familyBindings: new Map() },
      };
      const harness = createHarness(
        {},
        {
          catalog,
          importPending: true,
          reactScope: scope,
          state: {
            appServerStatusAtoms: [atom],
            appServerStatusBindings: [{ atom, managerToken }],
          },
        },
      );
      const revised = createHarness(
        {},
        {
          catalog: newCatalog,
          importPending: true,
          reactScope: scope,
          state: harness.state,
        },
      );
      const sendWindowRequest = (id: string) => {
        const request = { id, method: "model/list", params: {} };
        harness.window.dispatchEvent({
          type: "codex-message-from-view",
          detail: { type: "mcp-request", request },
        });
        expect(request.params).toEqual({ includeHidden: true });
      };
      const dispatchWindowResponse = (
        id: string,
        params?: { hostId?: string; modelProvider?: string },
      ) => {
        const result = modelResult();
        harness.window.dispatchEvent({
          type: "message",
          data: { type: "mcp-response", message: { id, result, params } },
        });
        return result;
      };
      try {
        await harness.execute();
        expect(harness.state.appServerClients).toHaveLength(1);
        const directResponse = manager
          .forHost("local")
          .sendRequest("model/list");
        sendWindowRequest("old");
        sendWindowRequest("late-remote");
        sendWindowRequest("late-other-provider");
        await revised.execute();
        completeOldRequest(modelResult());

        const directResult = await directResponse;
        const windowResult = dispatchWindowResponse("old");
        for (const result of [directResult, windowResult]) {
          expect(result.data).toMatchObject([
            { model: "first" },
            { model: "sol", displayName },
          ]);
          expect(result.data[1]).not.toHaveProperty("upstreamMetadata");
          expect(result.defaultModel).toMatchObject({
            model: "sol",
            displayName,
          });
          expect(result.defaultModel).not.toHaveProperty("upstreamMetadata");
          expect(result.default_model).toBe("sol");
        }
        expect(
          dispatchWindowResponse("late-remote", { hostId: "remote" }),
        ).toEqual(modelResult());
        expect(
          dispatchWindowResponse("late-other-provider", {
            modelProvider: "other",
          }),
        ).toEqual(modelResult());
        sendWindowRequest("current");
        expect(dispatchWindowResponse("current").data).toMatchObject([
          { model: "first" },
          { model: "sol", displayName, upstreamMetadata: "original upstream" },
        ]);
      } finally {
        revised.dispose();
        harness.dispose();
        queryClient.clear();
      }
    },
  );

  it.each([1, 128])(
    "projects each App Server model array once per response (%i received models)",
    async (modelCount) => {
      const harness = createHarness({});
      try {
        await harness.execute();
        const respond = (id: string, result: object) => {
          const request = { id, method: "model/list", params: {} };
          harness.window.dispatchEvent({
            type: "codex-message-from-view",
            detail: { type: "mcp-request", request },
          });
          expect(request.params).toEqual({ includeHidden: true });
          harness.window.dispatchEvent({
            type: "message",
            data: { type: "mcp-response", message: { id, result } },
          });
        };
        const sharedModels = Array.from({ length: modelCount }, (_, index) => ({
          model: index === 0 ? "sol" : `native-${index}`,
        }));
        const scan = vi.spyOn(sharedModels, "filter");
        const result = {
          data: sharedModels,
          models: sharedModels,
          availableModels: new Set(["native"]),
          default_model: "native",
        };

        respond("shared", result);

        expect(result.data).toBe(sharedModels);
        expect(result.models).toBe(sharedModels);
        expect(sharedModels.map(({ model }) => model)).toEqual(["sol"]);
        expect(result.availableModels).toEqual(new Set(["sol"]));
        expect(result.default_model).toBe("sol");
        expect(scan).toHaveBeenCalledTimes(1);

        scan.mockClear();
        const nestedModels: { model: string }[] = [];
        respond("nested", {
          models: sharedModels,
          data: { models: sharedModels, data: nestedModels },
        });

        expect(nestedModels.map(({ model }) => model)).toEqual(["sol"]);
        expect(scan).toHaveBeenCalledTimes(1);
      } finally {
        harness.dispose();
      }
    },
  );

  it.each([
    { helper: null, acknowledgedStatus: null, reinject: false, expected: true },
    ...(
      [
        ["substantive failure", "inProgress", true],
        ["generic failure", "inProgress", false],
        ["newer user stop", "inProgress", false],
        ["wrong thread acknowledgement", "inProgress", false],
        ["terminal acknowledgement", "failed", false],
      ] as const
    ).map(([label, acknowledgedStatus, expected]) => ({
      helper: "automatic" as const,
      label,
      acknowledgedStatus,
      reinject: false,
      expected,
    })),
    {
      helper: "startTurn",
      acknowledgedStatus: "inProgress",
      reinject: false,
      expected: true,
    },
    {
      helper: "startTurn",
      acknowledgedStatus: "inProgress",
      reinject: true,
      expected: true,
    },
    {
      helper: "startTurn",
      acknowledgedStatus: "completed",
      reinject: false,
      expected: false,
    },
    {
      helper: "steerTurn",
      acknowledgedStatus: "inProgress",
      reinject: false,
      expected: false,
    },
  ] as const)(
    "observes running turns with picker patches disabled ($helper, $acknowledgedStatus, reinject=$reinject, $label)",
    async (scenario) => {
      const { helper, acknowledgedStatus, reinject, expected } = scenario;
      const automaticCase = "label" in scenario ? scenario.label : null;
      const queryClient = new QueryClient();
      const picker = createPicker(queryClient);
      const native = createNativeVisibilityFixture(queryClient);
      const atomScope = {};
      const statusAtom = {
        scope: atomScope,
        kind: "signal-family",
        read() {},
        resolve() {},
      };
      const managerToken = { scope: atomScope, cache: "signal", resolve() {} };
      const managerFactory = new Function(
        'return function manager(e,t,n){var o=n("status-module"); return function(scope,host){const status=scope.get(o.M4,host); if(status.client)return status.client.rpc; throw Error("AppServerManager RPC is unavailable for hostId:");}}',
      )();
      native.webpack.cache.manager = {
        id: "manager",
        loaded: true,
        exports: {
          V: managerFactory(undefined, undefined, () => ({ M4: statusAtom })),
          p: managerToken,
        },
      };
      native.webpack.cache["status-module"] = {
        id: "status-module",
        loaded: true,
        exports: { M4: statusAtom },
      };
      Object.assign(native.webpack.requireModule, {
        m: { manager: managerFactory },
      });
      const baseTurnId = "fixture-turn";
      const successorTurnId = "successor-turn";
      let turnId = baseTurnId;
      let turnStatus = automaticCase
        ? "failed"
        : helper
          ? "idle"
          : "inProgress";
      let acknowledgeAutomatic: (() => void) | undefined;
      const automaticAcknowledgement = new Promise<object>((resolve) => {
        acknowledgeAutomatic = () =>
          resolve({
            threadId:
              automaticCase === "wrong thread acknowledgement"
                ? "foreign-thread"
                : "fixture-thread",
            turn: {
              id: successorTurnId,
              status: acknowledgedStatus,
              model: "sol",
            },
          });
      });
      const acknowledgement = Promise.resolve({
        turn: { id: "fixture-turn", status: acknowledgedStatus, model: "sol" },
      });
      const namedRequest = vi.fn(
        (_params: { threadId: string; model: string }) => {
          turnStatus = "failed";
          return acknowledgement;
        },
      );
      const sendRequest = vi.fn(
        async (method: string, _params?: object, _options?: unknown) => {
          if (automaticCase && method === "turn/start") {
            turnId = successorTurnId;
            return automaticAcknowledgement;
          }
          if (method === "turn/interrupt") return {};
          if (method === "thread/loaded/list")
            return { data: ["fixture-thread"], nextCursor: null };
          if (method === "thread/list")
            return { data: [], readStates: {}, nextCursor: null };
          if (method === "thread/read")
            return {
              thread: {
                id: "fixture-thread",
                source: "appServer",
                status:
                  turnStatus === "inProgress"
                    ? { type: "active", activeFlags: [] }
                    : { type: turnStatus === "idle" ? "idle" : "systemError" },
                model: "sol",
                modelProvider: provider,
                turns: [],
              },
            };
          if (method === "thread/turns/list")
            return {
              data: [
                {
                  id: turnId,
                  status: turnStatus,
                  items: [],
                  itemsView: "notLoaded",
                  error:
                    turnStatus === "inProgress"
                      ? null
                      : automaticCase
                        ? {
                            message:
                              turnId === successorTurnId &&
                              automaticCase === "generic failure"
                                ? "Something went wrong."
                                : "The upstream connection timed out.",
                          }
                        : {
                            message:
                              "You've hit your usage limit. Try again later.",
                            codexErrorInfo: "usageLimitExceeded",
                          },
                },
              ],
              nextCursor: null,
            };
          if (method === "model/list") return rawModels;
          throw new Error("Unexpected app-server request");
        },
      );
      const rpc = Object.assign(function rpc() {}, {
        sendRequest,
        startTurn: namedRequest,
        steerTurn: namedRequest,
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      });
      Object.setPrototypeOf(rpc, {
        dup() {},
        onRpcBroken() {},
        map() {},
        toString: () => "[object RpcStub]",
      });
      const rpcClient = { hostId: "local", rpc };
      const managerProvider = { forHost: (_host: string) => rpc };
      Object.assign(native.scope, {
        scope: atomScope,
        get: (token: object) => {
          if (token === statusAtom)
            return { status: "ready", client: rpcClient };
          if (token === managerToken) return managerProvider;
          return native.get(token);
        },
      });
      const harness = createHarness(native.webpack.namespace, {
        reactScope: native.scope,
        recoveryOnly: true,
      });
      let upgraded: ReturnType<typeof createHarness> | undefined;
      try {
        expect(await harness.execute()).toMatchObject({ recoveryOnly: true });
        expect(harness.state.appServerClients).toHaveLength(1);
        expect(sendRequest).toHaveBeenCalledWith("thread/loaded/list", {
          cursor: null,
          limit: 32,
        });
        const loadedListCalls = () =>
          sendRequest.mock.calls.filter(
            ([method]) => method === "thread/loaded/list",
          ).length;
        const requestCalls = (method: string) =>
          sendRequest.mock.calls.filter(
            ([calledMethod]) => calledMethod === method,
          ).length;
        expect(loadedListCalls()).toBe(1);
        expect(requestCalls("thread/read")).toBe(1);
        expect(requestCalls("thread/turns/list")).toBe(helper ? 0 : 1);
        await harness.tick();
        expect(loadedListCalls()).toBe(1);
        let hook = managerProvider.forHost("local");
        const modelListParams = { limit: 5 };
        expect(await hook.sendRequest("model/list", modelListParams)).toBe(
          rawModels,
        );
        expect(sendRequest).toHaveBeenLastCalledWith(
          "model/list",
          modelListParams,
          undefined,
        );
        expect(picker.efforts()).toEqual(nativeVisibleEfforts);
        expect(harness.state.reasoningQueryCaches?.size ?? 0).toBe(0);
        expect(harness.window.addEventListener).not.toHaveBeenCalled();

        if (reinject) {
          upgraded = createHarness(native.webpack.namespace, {
            reactScope: native.scope,
            recoveryOnly: true,
            runtimeFingerprint: "modern-runtime-upgrade",
            state: harness.state,
          });
          expect(await upgraded.execute()).toMatchObject({
            recoveryOnly: true,
          });
          const previousHook = hook;
          hook = managerProvider.forHost("local");
          expect(hook).not.toBe(previousHook);
        }
        if (helper === "automatic") {
          const { state } = harness;
          const recoveryId = "automatic-recovery";
          expect(
            state.startCodexContinuation?.(
              "fixture-thread",
              recoveryId,
              "sol",
              Date.now(),
              baseTurnId,
            ),
          ).toMatchObject({ started: true });
          await vi.waitFor(() =>
            expect(state.readCodexContinuationJob?.(recoveryId)).toMatchObject({
              status: "prepared",
              baseTurnId,
            }),
          );
          expect(state.confirmCodexContinuation?.(recoveryId)).toMatchObject({
            started: true,
          });
          await vi.waitFor(() =>
            expect(state.readCodexContinuationJob?.(recoveryId)).toMatchObject({
              status: "confirmed",
            }),
          );
          expect(state.commitCodexContinuation?.(recoveryId)).toMatchObject({
            started: true,
          });
          expect(sendRequest).toHaveBeenCalledWith("turn/start", {
            threadId: "fixture-thread",
            input: [{ type: "text", text: "continue" }],
          });
          // The successor failed before a scan could see it running. There is
          // no unread receipt or proxy evidence, and a send alone is not proof.
          expect(
            await state.collectCodexNativeUsageLimitCandidates?.(),
          ).toEqual({ candidates: [], complete: true });
          if (automaticCase === "newer user stop")
            await hook.sendRequest("turn/interrupt", {
              threadId: "fixture-thread",
              turnId,
            });
          acknowledgeAutomatic?.();
          await vi.waitFor(() =>
            expect(state.readCodexContinuationJob?.(recoveryId)).toMatchObject({
              status: "completed",
              mutationAttempted: true,
              submitted: automaticCase !== "wrong thread acknowledgement",
            }),
          );
          expect(requestCalls("turn/start")).toBe(1);
          expect(namedRequest).not.toHaveBeenCalled();
        } else if (helper) {
          const params = { threadId: "fixture-thread", model: "sol" };
          const result = hook[helper](params);
          expect(result).toBe(acknowledgement);
          await result;
          expect(namedRequest.mock.calls).toEqual([[params]]);
          expect(harness.state.codexUserTurnActions).toMatchObject({
            "fixture-thread": { method: "turn/start" },
          });
        } else {
          turnStatus = "failed";
        }
        expect(harness.setInterval).toHaveBeenCalledTimes(1);
        expect(
          await harness.state.collectCodexNativeUsageLimitCandidates?.(),
        ).toEqual({
          candidates: expected
            ? [
                expect.objectContaining({
                  threadId: "fixture-thread",
                  turnId,
                }),
              ]
            : [],
          complete: true,
        });
      } finally {
        upgraded?.dispose();
        harness.dispose();
        picker.dispose();
        queryClient.clear();
      }
    },
  );

  it("keeps the installed picker and its catalog when recovery attaches to a full runtime", async () => {
    const queryClient = new QueryClient();
    const picker = createPicker(queryClient);
    const native = createNativeVisibilityFixture(queryClient);
    const full = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    try {
      await full.execute();
      const runtimeGeneration = full.state.runtimeGeneration;
      const installedPayload = full.state.payload;
      const collect = full.state.collectCodexNativeUsageLimitCandidates;
      const recovery = createHarness(native.webpack.namespace, {
        reactScope: native.scope,
        recoveryOnly: true,
        state: full.state,
      });
      expect(await recovery.execute()).toMatchObject({ recoveryOnly: false });
      expect(full.state.collectCodexNativeUsageLimitCandidates).toBe(collect);
      expect(full.state.runtimeGeneration).toBe(runtimeGeneration);
      expect(full.state.payload).toBe(installedPayload);
      expect(recovery.setInterval).not.toHaveBeenCalled();
      expect(picker.efforts()).toEqual(allEfforts);
    } finally {
      full.dispose();
      picker.dispose();
      queryClient.clear();
    }
  });

  it("rebinds a positively mounted retained RPC scope before pending bundle discovery", async () => {
    const queryClient = new QueryClient();
    const rpcBase = {
      dup() {},
      onRpcBroken() {},
      map() {},
      toString() {
        return "[object RpcStub]";
      },
    };
    const rpc = Object.assign(function rpc() {}, {
      sendRequest: vi.fn(async () => ({})),
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    });
    Object.setPrototypeOf(rpc, rpcBase);
    const client = { hostId: "local", rpc };
    const atomScope = {};
    const statusAtom = { scope: atomScope };
    const managerToken = {};
    const provider = { forHost: () => rpc };
    const scope = {
      scope: atomScope,
      chain: {},
      queryClient,
      get(token: unknown) {
        return token === managerToken ? provider : { status: "ready", client };
      },
      set() {},
      watch() {},
      node: {
        queryClient,
        familyBindings: new Map(),
      },
    };
    const alias = { ...scope };
    const orphan = {
      chain: {},
      queryClient,
      get() {},
      set() {},
      watch() {},
      node: { queryClient },
    };
    const harness = createHarness(
      {},
      {
        reactScope: scope,
        importPending: true,
        state: {
          appServerStatusAtoms: [statusAtom],
          appServerStatusBindings: [{ atom: statusAtom, managerToken }],
          rendererRuntimeFingerprint: "old-runtime",
          scopedAppServerScopeCandidates: new Set([orphan, scope, alias]),
        },
      },
    );
    try {
      await harness.execute();
      expect(harness.state.appServerPatchInstalled).toBe(true);
      expect(harness.state.appServerClients).toHaveLength(1);
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([scope]),
      );
      const detached = createHarness(
        {},
        {
          reactScope: { replacementRoot: true },
          importPending: true,
          state: {
            rendererRuntimeFingerprint: "old-runtime",
            scopedAppServerScopeCandidates: new Set([scope]),
          },
        },
      );
      try {
        await detached.execute();
        expect(detached.state.appServerPatchInstalled).not.toBe(true);
        expect(detached.state.appServerClients).toEqual([]);
      } finally {
        detached.dispose();
      }
    } finally {
      harness.dispose();
      queryClient.clear();
    }
  });

  it("keeps both mounted RPC families of a retained brand through warm refresh", async () => {
    const queryClient = new QueryClient();
    const atomScope = {};
    const statusAtom = {
      scope: atomScope,
      kind: "signal-family",
      read() {},
      resolve() {},
    };
    const managerToken = { scope: atomScope, cache: "signal", resolve() {} };
    const managerFactory = new Function(
      'return function manager(e,t,n){var o=n("fixture"); return function(scope,host){const status=scope.get(o.M4,host); if(status.client)return status.client.rpc; throw Error("AppServerManager RPC is unavailable for hostId:");}}',
    )();
    const webpack = createWebpackNamespace({ M4: statusAtom });
    webpack.cache.manager = {
      id: "manager",
      loaded: true,
      exports: {
        V: managerFactory(undefined, undefined, () => ({ M4: statusAtom })),
        p: managerToken,
      },
    };
    webpack.factories.manager = managerFactory;
    const createRpcScope = () => {
      const rpc = Object.assign(function rpc() {}, {
        sendRequest: vi.fn(async () => ({ data: [], nextCursor: null })),
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      });
      Object.setPrototypeOf(rpc, {
        dup() {},
        onRpcBroken() {},
        map() {},
        toString: () => "[object RpcStub]",
      });
      const client = { hostId: "local", rpc };
      const provider = { forHost: () => rpc };
      return {
        scope: atomScope,
        chain: {},
        queryClient,
        get(token: unknown) {
          return token === managerToken
            ? provider
            : { status: "ready", client };
        },
        set() {},
        watch() {},
        node: { queryClient, familyBindings: new Map() },
      };
    };
    const first = createRpcScope();
    const second = createRpcScope();
    let resolveNumericImport!: (namespace: object) => void;
    const numericImport = new Promise<object>((resolve) => {
      resolveNumericImport = resolve;
    });
    const currentScopeCandidates = new Set([first, second]);
    const harness = createHarness(webpack.namespace, {
      reactScope: first,
      additionalReactScopes: [second],
      numericImport,
      state: {
        rendererRuntimeFingerprint: runtimeFingerprint,
        appServerStatusAtoms: [statusAtom],
        appServerStatusBindings: [{ atom: statusAtom, managerToken }],
        scopedAppServerScopeCandidates: currentScopeCandidates,
        scopedAppServerScopeScanComplete: false,
        appServerModuleRetryAt: Infinity,
        nativeReasoningScopeRetryAt: Infinity,
      },
    });
    const rpcOwners = () =>
      harness.state.scopedAppServerRpcClientOwners as Map<
        object,
        (() => boolean)[]
      >;
    try {
      await harness.execute();
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        currentScopeCandidates,
      );
      expect(rpcOwners().size).toBe(2);
      expect(harness.state.webpackPickerDiscoveryPromise).toBeInstanceOf(
        Promise,
      );

      resolveNumericImport(webpack.namespace);
      await harness.tick();
      expect(harness.state.webpackPickerDiscoveryPromise).toBeNull();
      expect(harness.state.appServerScopeHints).toEqual([first]);
      expect(harness.state.scopedAppServerScopeScanComplete).toBe(false);
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        currentScopeCandidates,
      );
      const currentOwnerChecks = Array.from(rpcOwners().values()).flat();
      expect(currentOwnerChecks.map((check) => check())).toEqual([true, true]);

      harness.replaceReactRoot(first);
      expect(currentOwnerChecks.map((check) => check())).toEqual([true, false]);
    } finally {
      harness.dispose();
      queryClient.clear();
    }
  });

  it("verifies recovery through the 24th module while an earlier entry remains pending", async () => {
    const queryClient = new QueryClient();
    const atomScope = {};
    const statusAtom = {
      scope: atomScope,
      kind: "signal-family",
      read() {},
      resolve() {},
    };
    const managerToken = { scope: atomScope, cache: "signal", resolve() {} };
    const managerFactory = new Function(
      'return function manager(e,t,n){var o=n("fixture"); return function(scope,host){const status=scope.get(o.M4,host); if(status.client)return status.client.rpc; throw Error("AppServerManager RPC is unavailable for hostId:");}}',
    )();
    const webpack = createWebpackNamespace({ M4: statusAtom });
    webpack.cache.manager = {
      id: "manager",
      loaded: true,
      exports: {
        V: managerFactory(undefined, undefined, () => ({ M4: statusAtom })),
        p: managerToken,
      },
    };
    webpack.factories.manager = managerFactory;
    const rpc = Object.assign(function rpc() {}, {
      sendRequest: vi.fn(async () => ({
        data: [],
        readStates: {},
        nextCursor: null,
      })),
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    });
    Object.setPrototypeOf(rpc, {
      dup() {},
      onRpcBroken() {},
      map() {},
      toString: () => "[object RpcStub]",
    });
    const client = { hostId: "local", rpc };
    const provider = { forHost: () => rpc };
    const scope = {
      scope: atomScope,
      chain: {},
      queryClient,
      get(token: unknown) {
        if (token === managerToken) return provider;
        if (token === statusAtom) return { status: "ready", client };
      },
      set() {},
      watch() {},
      node: { queryClient, familyBindings: new Map() },
    };
    let resolveFirstImport!: (namespace: object) => void;
    const numericImport = new Promise<object>((resolve) => {
      resolveFirstImport = resolve;
    });
    const lateUrl = "https://codex.test/assets/348411.fixture.js";
    const bootstrapUrls = Array.from(
      { length: 22 },
      (_, index) => `https://codex.test/assets/${350000 + index}.fixture.js`,
    );
    const earlierUrls = [entryUrl, ...bootstrapUrls];
    const scripts = earlierUrls.map((src) => ({ src, type: "module" }));
    const moduleNamespaces = Object.fromEntries(
      bootstrapUrls.map((url) => [url, {}]),
    );
    moduleNamespaces[lateUrl] = webpack.namespace;
    const harness = createHarness(
      {},
      {
        reactScope: scope,
        scripts,
        numericImport,
        moduleNamespaces,
        useRealTimeouts: true,
      },
    );
    const startedAt = Date.now();
    const now = vi.spyOn(Date, "now").mockReturnValue(startedAt);
    try {
      await harness.execute();
      expect(harness.state.appServerClients).toEqual([]);
      expect(
        await harness.state.collectCodexNativeUsageLimitCandidates?.(),
      ).toBeNull();
      const firstDiscovery = harness.state.webpackPickerDiscoveryPromise;

      scripts.push({ src: lateUrl, type: "module" });
      const expectedImports = [...earlierUrls, lateUrl].map((url) => [url]);
      now.mockReturnValue(startedAt + 6000);
      await harness.tick();
      expect(harness.importModule.mock.calls).toEqual(expectedImports);
      expect(harness.state.appServerPatchInstalled).toBe(true);
      expect(harness.state.appServerClients).toHaveLength(1);
      expect(
        await harness.state.collectCodexNativeUsageLimitCandidates?.(),
      ).toEqual({ candidates: [], complete: true });
      const lateDiscovery = harness.state.webpackPickerDiscoveryPromise;
      expect(lateDiscovery).toBeInstanceOf(Promise);
      expect(lateDiscovery).not.toBe(firstDiscovery);

      scripts.reverse();
      now.mockReturnValue(startedAt + 12000);
      await harness.tick();
      expect(harness.state.webpackPickerDiscoveryPromise).toBe(lateDiscovery);
      expect(harness.importModule.mock.calls).toEqual(expectedImports);

      scripts.splice(1);
      now.mockReturnValue(startedAt + 18000);
      await harness.tick();
      expect(harness.state.webpackPickerDiscoveryPromise).toBeNull();
      expect(harness.state.webpackPickerDiscovery).toMatchObject({
        entryCount: 1,
      });
      resolveFirstImport(createWebpackNamespace({}).namespace);
      await harness.tick();
      expect(harness.state.webpackPickerDiscovery).toMatchObject({
        entryCount: 1,
      });
      expect(harness.state.webpackPickerNamespaces).toEqual(
        new Map([[lateUrl, webpack.namespace]]),
      );
      expect(harness.state.appServerClients).toHaveLength(1);
    } finally {
      resolveFirstImport({});
      await harness.state.webpackPickerDiscoveryPromise;
      now.mockRestore();
      harness.dispose();
      queryClient.clear();
    }
  });

  it("discovers an initialized Rspack cache and restores native-filtered Max/Ultra only for the managed local picker", async () => {
    const client = new QueryClient();
    const local = createPicker(client);
    const remote = createPicker(client, "ssh-host");
    const otherProvider = createPicker(client, "local", "another-provider");
    const getter = vi.fn(() => {
      throw new Error("Arbitrary export getters must never run");
    });
    const request = vi.fn();
    const exports = {
      pickerClient: client,
      unrelatedRequestClient: {
        hostId: "local",
        sendRequest: request,
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      },
    };
    Object.defineProperty(exports, "unsafe", { get: getter });
    const webpack = createWebpackNamespace(exports);
    const harness = createHarness(webpack.namespace);
    try {
      expect(local.efforts()).toEqual(nativeVisibleEfforts);
      expect(local.data().hasModelSupportingMaxReasoningEffort).toBe(true);
      await harness.execute();
      expect(local.efforts()).toEqual(allEfforts);
      expect(local.data().hasModelSupportingMaxReasoningEffort).toBe(true);
      expect(local.data().hasModelSupportingUltraReasoningEffort).toBe(true);
      expect(remote.efforts()).toEqual(nativeVisibleEfforts);
      expect(otherProvider.efforts()).toEqual(nativeVisibleEfforts);
      expect(harness.state.reasoningQueryCaches?.size).toBe(1);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
      });
      expect(harness.state.appServerClients ?? []).toEqual([]);
      expect(harness.state.appServerPatchInstalled).not.toBe(true);
      expect(harness.importModule).toHaveBeenCalledWith(entryUrl);
      expect(webpack.requireModule).not.toHaveBeenCalled();
      expect(webpack.factory).not.toHaveBeenCalled();
      expect(getter).not.toHaveBeenCalled();
      expect(request).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      local.dispose();
      remote.dispose();
      otherProvider.dispose();
      client.clear();
    }
  });

  it("carries the backend-shaped GPT-6.2 Sol catalog through the mounted picker", async () => {
    const client = new QueryClient();
    const model = "gpt-6.2-sol";
    const backendEfforts = allEfforts.map((effort) => ({
      effort,
      description: `${effort} effort`,
    }));
    const staleEfforts = [{ reasoningEffort: "ultra", description: "Ultra" }];
    const pickerRawModels = {
      data: [{ model, supportedReasoningEfforts: staleEfforts }],
    };
    const picker = createPicker(
      client,
      "local",
      ["fixture-account", { modelProvider: provider }, "fixture-catalog"],
      pickerRawModels,
    );
    const native = createNativeVisibilityFixture(
      client,
      new Set([...nativeVisibleEfforts, "ultra"]),
    );
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      catalog: {
        ...payload(),
        modelNames: [model],
        models: [
          {
            model,
            supported_reasoning_levels: backendEfforts,
            supportedReasoningEfforts: staleEfforts,
            default_reasoning_level: "max",
            defaultReasoningEffort: "ultra",
          },
        ],
      },
    });
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(picker.data().defaultModel).toMatchObject({
        model,
        defaultReasoningEffort: "max",
        supportedReasoningLevels: backendEfforts,
      });
      expect([...native.enabled]).toEqual([...nativeVisibleEfforts, "ultra"]);
      expect(nativeVisible(picker, native.scope.get(native.atom))).toEqual(
        allEfforts,
      );
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
        missingMaxModelCount: 0,
        missingUltraModelCount: 0,
      });
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("repairs native Max visibility while leaving the separate Ultra gate untouched", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client);
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(nativeVisible(picker, native.enabled)).toEqual(
        nativeVisibleEfforts,
      );
      expect(nativeVisible(picker, native.scope.get(native.atom))).toEqual([
        ...nativeVisibleEfforts,
        "max",
      ]);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "mismatch",
        missingMaxModelCount: 0,
        missingUltraModelCount: 1,
      });
      expect(
        harness.state.nativeReasoningVisibilityReconciliation,
      ).toMatchObject({
        status: "known",
        managed: true,
        patchedScopes: 1,
      });
      native.enabled.add("max");
      native.enabled.add("ultra");
      expect(nativeVisible(picker, native.enabled)).toEqual(allEfforts);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
        missingMaxModelCount: 0,
        missingUltraModelCount: 0,
      });
      expect(native.get).toHaveBeenCalledWith(native.atom);
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("reconciles native Max on the next heartbeat when the picker query loads after installation", async () => {
    const client = new QueryClient();
    const native = createNativeVisibilityFixture(client);
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    let picker: ReturnType<typeof createPicker> | undefined;
    try {
      await harness.execute();
      expect(client.getQueryCache().getAll()).toEqual([]);
      expect(native.scope.get(native.atom).has("max")).toBe(false);

      picker = createPicker(client, "local", [
        "fixture-account",
        { modelProvider: provider },
        "fixture-catalog",
      ]);
      expect(native.scope.get(native.atom).has("max")).toBe(false);

      await harness.tick();
      expect(nativeVisible(picker, native.scope.get(native.atom))).toEqual([
        ...nativeVisibleEfforts,
        "max",
      ]);
      expect(
        harness.state.nativeReasoningVisibilityReconciliation,
      ).toMatchObject({
        status: "known",
        managed: true,
        patchedScopes: 1,
      });
    } finally {
      harness.dispose();
      picker?.dispose();
      client.clear();
    }
  });

  it.each([
    {
      label: "OpenRouter minimal without Max",
      efforts: ["minimal"],
      enabled: [],
    },
    {
      label: "OpenRouter low/high without Max",
      efforts: ["low", "high"],
      enabled: ["medium"],
    },
  ])(
    "reconciles every declared native graded effort: $label",
    async ({ efforts, enabled }) => {
      const client = new QueryClient();
      const picker = createPicker(client);
      const native = createNativeVisibilityFixture(client, new Set(enabled));
      const catalog = payload();
      catalog.models[0].supported_reasoning_levels = efforts;
      const harness = createHarness(native.webpack.namespace, {
        reactScope: native.scope,
        catalog,
      });
      const original = native.scope.get;
      try {
        await harness.execute();
        expect(picker.efforts()).toEqual(efforts);
        expect(nativeVisible(picker, native.scope.get(native.atom))).toEqual(
          efforts,
        );
        expect([...native.enabled]).toEqual(enabled);
        expect(
          harness.state.nativeReasoningVisibilityReconciliation,
        ).toMatchObject({
          status: "known",
          managed: true,
          patchedScopes: 1,
        });
        expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject(
          {
            status: "ready",
            missingMaxModelCount: 0,
            missingUltraModelCount: 0,
          },
        );
        expect(native.scope.get).not.toBe(original);
        expect(native.resolve).not.toHaveBeenCalled();
        expect(native.set).not.toHaveBeenCalled();
        expect(native.watch).not.toHaveBeenCalled();
        expect(harness.state.appServerClients ?? []).toEqual([]);

        // When the authoritative catalog removes the effort, the wrapper must
        // disappear rather than remembering the previous model's declaration.
        catalog.models[0].supported_reasoning_levels = [];
        const replacement = createHarness(native.webpack.namespace, {
          reactScope: native.scope,
          catalog,
          state: harness.state,
        });
        await replacement.execute();
        expect(native.scope.get).toBe(original);
        expect([...native.enabled]).toEqual(enabled);
        expect(picker.efforts()).toEqual([]);
        replacement.dispose();
      } finally {
        harness.dispose();
        picker.dispose();
        client.clear();
      }
    },
  );

  it("shares one numeric inventory between picker and continuation discovery", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    const publishedInventories: unknown[] = [];
    let currentInventory: unknown;
    Object.defineProperty(harness.state, "webpackPickerDiscovery", {
      configurable: true,
      get: () => currentInventory,
      set: (value: unknown) => {
        currentInventory = value;
        if (value) publishedInventories.push(value);
      },
    });
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      expect(publishedInventories).toHaveLength(1);
      await harness.tick();
      expect(publishedInventories).toHaveLength(1);
      expect(
        harness.importModule.mock.calls.filter(([url]) => url === entryUrl),
      ).toHaveLength(1);
      expect(native.webpack.requireModule).not.toHaveBeenCalled();
      expect(native.webpack.factory).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("installs the heartbeat while a numeric import stays unresolved and recovers without duplicate discovery jobs", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    let resolveImport!: (namespace: object) => void;
    const numericImport = new Promise<object>((resolve) => {
      resolveImport = resolve;
    });
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      numericImport,
    });
    let completed = false;
    const installation = harness.execute().then((result) => {
      completed = true;
      return result;
    });
    const now = vi.spyOn(Date, "now");
    try {
      for (let index = 0; index < 512; index += 1) await Promise.resolve();
      expect(completed).toBe(true);
      expect(harness.setInterval).toHaveBeenCalledTimes(1);
      expect(harness.state.interval).toBe(1);
      expect(harness.state.messagePatchInstalled).toBe(true);
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "unverified",
      );
      const pendingJob = harness.state.webpackPickerDiscoveryPromise;
      expect(pendingJob).toBeInstanceOf(Promise);
      const startedAt = Date.now();
      for (let tick = 1; tick <= 3; tick += 1) {
        now.mockReturnValue(startedAt + tick * 6000);
        await harness.tick();
        expect(harness.state.webpackPickerDiscoveryPromise).toBe(pendingJob);
        expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
          "unverified",
        );
      }
      expect(
        harness.importModule.mock.calls.filter(([url]) => url === entryUrl),
      ).toHaveLength(1);
      resolveImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      await harness.tick();
      expect(harness.state.webpackPickerDiscoveryPromise).toBeNull();
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
        missingMaxModelCount: 0,
        missingUltraModelCount: 0,
      });
      expect(native.webpack.requireModule).not.toHaveBeenCalled();
      expect(native.webpack.factory).not.toHaveBeenCalled();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      resolveImport(native.webpack.namespace);
      await installation;
      now.mockRestore();
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("observes a newly mounted running turn while the named signals import is pending", async () => {
    const url =
      "https://codex.test/assets/app-server-manager-signals-fixture.js";
    let resolveImport!: (namespace: object) => void;
    const pendingImport = new Promise<object>((resolve) => {
      resolveImport = resolve;
    });
    const threadId = "fixture-thread";
    const turnId = "fixture-turn";
    let failed = false;
    const sendRequest = vi.fn(async (method: string) => {
      if (method === "thread/loaded/list")
        return { data: [threadId], nextCursor: null };
      if (method === "thread/list")
        return { data: [], readStates: {}, nextCursor: null };
      if (method === "thread/read")
        return {
          thread: {
            id: threadId,
            source: "appServer",
            status: failed
              ? { type: "systemError" }
              : { type: "active", activeFlags: [] },
            model: "sol",
            modelProvider: provider,
            turns: [],
          },
        };
      if (method === "thread/turns/list")
        return {
          data: [
            {
              id: turnId,
              status: failed ? "failed" : "inProgress",
              items: [],
              itemsView: "notLoaded",
              error: failed ? { codexErrorInfo: "usageLimitExceeded" } : null,
            },
          ],
          nextCursor: null,
        };
      throw new Error("Unexpected app-server request");
    });
    const requestClient = {
      hostId: "local",
      sendRequest,
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    };
    const reactContainer = document.createElement("div");
    const harness = createHarness(
      {},
      {
        reactContainer,
        scripts: [{ src: url, type: "module" }],
        moduleNamespaces: { [url]: pendingImport },
        useRealTimeouts: true,
      },
    );
    document.body.appendChild(reactContainer);
    const startedAt = Date.now();
    const now = vi.spyOn(Date, "now").mockReturnValue(startedAt);
    let completed = false;
    const installation = harness.execute().then(() => {
      completed = true;
    });
    try {
      for (let index = 0; index < 512; index += 1) await Promise.resolve();
      expect(harness.importModule.mock.calls).toEqual([[url]]);
      expect(completed).toBe(true);
      expect(harness.setInterval).toHaveBeenCalledTimes(1);
      expect(harness.state.appServerPatchInstalled).toBe(false);

      reactContainer.appendChild(
        Object.assign(document.createElement("div"), {
          __reactContainer$fixture: { requestClient },
        }),
      );
      await Promise.resolve();
      now.mockReturnValue(startedAt + 6_000);
      await harness.tick();
      expect(harness.state.appServerPatchInstalled).toBe(true);
      expect(requestClient.sendRequest).not.toBe(sendRequest);
      expect(
        await harness.state.collectCodexNativeUsageLimitCandidates?.(),
      ).toEqual({ candidates: [], complete: true });

      failed = true;
      expect(
        await harness.state.collectCodexNativeUsageLimitCandidates?.(),
      ).toEqual({
        candidates: [expect.objectContaining({ threadId, turnId })],
        complete: true,
      });

      const installedHook = requestClient.sendRequest;
      now.mockReturnValue(startedAt + 31_000);
      await harness.tick();
      expect(harness.importModule.mock.calls).toEqual([[url]]);
      expect(requestClient.sendRequest).toBe(installedHook);
    } finally {
      resolveImport({});
      await installation;
      now.mockRestore();
      harness.dispose();
      reactContainer.remove();
    }
  });

  it("reconciles native reasoning visibility when numeric discovery resolves after the heartbeat", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(
      client,
      new Set(nativeVisibleEfforts),
    );
    let resolveImport!: (namespace: object) => void;
    const numericImport = new Promise<object>((resolve) => {
      resolveImport = resolve;
    });
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      numericImport,
    });
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      resolveImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "mismatch",
        missingMaxModelCount: 0,
        missingUltraModelCount: 1,
      });
      expect(
        harness.state.nativeReasoningVisibilityReconciliation,
      ).toMatchObject({
        status: "known",
        managed: true,
        patchedScopes: 1,
      });
    } finally {
      resolveImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("keeps a successor discovery job and import cache when an old generation import rejects", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    let rejectOldImport!: (error: Error) => void;
    const oldImport = new Promise<object>((_resolve, reject) => {
      rejectOldImport = reject;
    });
    let resolveCurrentImport!: (namespace: object) => void;
    const currentImport = new Promise<object>((resolve) => {
      resolveCurrentImport = resolve;
    });
    const state: RuntimeState = {};
    const previous = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      numericImport: oldImport,
      runtimeFingerprint: "previous-discovery-generation",
      state,
    });
    const current = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      numericImport: currentImport,
      runtimeFingerprint: "current-discovery-generation",
      state,
    });
    try {
      await previous.execute();
      await current.execute();
      const currentJob = state.webpackPickerDiscoveryPromise;
      const promises = state.modulePromises as Map<string, Promise<object>>;
      const key = `webpack-entry:${entryUrl}`;
      const currentModulePromise = promises.get(key);
      expect(currentModulePromise).toBeInstanceOf(Promise);
      rejectOldImport(new Error("Redacted previous-generation import failure"));
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      expect(state.webpackPickerDiscoveryPromise).toBe(currentJob);
      expect(promises.get(key)).toBe(currentModulePromise);
      expect(state.failures).not.toContain(
        "Redacted previous-generation import failure",
      );
      expect(state.readCodexModelPickerDiagnostics?.().status).toBe(
        "unverified",
      );
      resolveCurrentImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      await current.tick();
      expect(state.webpackPickerDiscoveryPromise).toBeNull();
      expect(state.readCodexModelPickerDiagnostics?.().status).toBe("ready");
      expect(
        current.importModule.mock.calls.filter(([url]) => url === entryUrl),
      ).toHaveLength(1);
    } finally {
      rejectOldImport(new Error("Redacted previous-generation cleanup"));
      resolveCurrentImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      current.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("does not let a same-fingerprint old discovery finalize a still-pending successor job", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    let resolveInitialImport!: (namespace: object) => void;
    const initialImport = new Promise<object>((resolve) => {
      resolveInitialImport = resolve;
    });
    let resolveSecondImport!: (namespace: object) => void;
    const secondImport = new Promise<object>((resolve) => {
      resolveSecondImport = resolve;
    });
    const secondEntryUrl = "https://codex.test/assets/348411.fixture.js";
    const state: RuntimeState = {};
    const previous = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      numericImport: initialImport,
      state,
    });
    const current = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      scripts: [
        { src: entryUrl, type: "module" },
        { src: secondEntryUrl, type: "module" },
      ],
      moduleNamespaces: { [secondEntryUrl]: secondImport },
      state,
    });
    try {
      await previous.execute();
      const oldJob = state.webpackPickerDiscoveryPromise;
      await current.execute();
      const currentJob = state.webpackPickerDiscoveryPromise;
      expect(currentJob).not.toBe(oldJob);
      resolveInitialImport(native.webpack.namespace);
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      expect(state.webpackPickerDiscoveryPromise).toBe(currentJob);
      expect(state.nativeReasoningVisibilityAtoms).toEqual([]);
      expect(current.importModule).toHaveBeenCalledWith(secondEntryUrl);
      expect(state.readCodexModelPickerDiagnostics?.().status).toBe(
        "unverified",
      );
      await current.tick();
      expect(state.webpackPickerDiscoveryPromise).toBe(currentJob);
      resolveSecondImport({});
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      await current.tick();
      expect(state.webpackPickerDiscoveryPromise).toBeNull();
      expect(state.readCodexModelPickerDiagnostics?.().status).toBe("ready");
      expect(previous.importModule).toHaveBeenCalledTimes(1);
      expect(current.importModule).toHaveBeenCalledTimes(1);
    } finally {
      resolveInitialImport(native.webpack.namespace);
      resolveSecondImport({});
      for (let index = 0; index < 256; index += 1) await Promise.resolve();
      current.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("keeps current native proof available during a routine initialized-cache rescan", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      harness.state.appServerModuleRetryAt = 0;
      harness.state.webpackPickerDiscoveryRetryAt = 0;
      harness.pulse();
      // A cached ESM import is still an await boundary. Never publish an empty
      // atom list between inspecting the same current initialized cache and
      // committing its current native visibility token.
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      await harness.tick();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(native.webpack.requireModule).not.toHaveBeenCalled();
      expect(native.webpack.factory).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("retries a late initialized native atom without waiting for continuation module backoff", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const nativeModule = native.webpack.cache.Q3tq;
    delete native.webpack.cache.Q3tq;
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    const now = vi.spyOn(Date, "now");
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      const startedAt = Date.now();
      harness.state.appServerModuleRetryAt = startedAt + 30000;
      native.webpack.cache.Q3tq = nativeModule;
      now.mockReturnValue(startedAt + 6000);
      await harness.tick();
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
        missingMaxModelCount: 0,
        missingUltraModelCount: 0,
      });
      expect(harness.state.appServerModuleRetryAt).toBe(startedAt + 30000);
      expect(harness.importModule).toHaveBeenCalledWith(entryUrl);
      expect(native.webpack.requireModule).not.toHaveBeenCalled();
      expect(native.webpack.factory).not.toHaveBeenCalled();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      now.mockRestore();
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("refreshes changed current native scope ownership independently of continuation module backoff", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      const scanStartedAt = harness.state.scopedAppServerScopesScannedAt;
      await harness.tick();
      expect(harness.state.scopedAppServerScopesScannedAt).toBe(scanStartedAt);
      expect(harness.state.nativeReasoningScopeRetryAt).toBe(0);
      const retryAt = Date.now() + 30000;
      harness.state.appServerModuleRetryAt = retryAt;
      harness.replaceReactRoot(native.scope);
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "unverified",
      );
      await harness.tick();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      expect(harness.state.appServerModuleRetryAt).toBe(retryAt);
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([native.scope]),
      );
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("bounds repeated native owner rescans without borrowing the previous React root's readiness", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    const now = vi.spyOn(Date, "now");
    try {
      await harness.execute();
      const startedAt = Date.now();
      now.mockReturnValue(startedAt);
      harness.state.appServerModuleRetryAt = startedAt + 30000;
      harness.replaceReactRoot(native.scope);
      await harness.tick();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      expect(harness.state.nativeReasoningScopeRetryAt).toBe(startedAt + 5000);
      harness.replaceReactRoot(native.scope);
      await harness.tick();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "unverified",
      );
      expect(harness.state.nativeReasoningScopeRetryAt).toBe(startedAt + 5000);
      now.mockReturnValue(startedAt + 6000);
      await harness.tick();
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
        "ready",
      );
      expect(harness.state.nativeReasoningScopeRetryAt).toBe(startedAt + 11000);
    } finally {
      now.mockRestore();
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("does not promote an orphaned module-export scope into current React ownership", async () => {
    const currentClient = new QueryClient();
    const orphanClient = new QueryClient();
    const currentPicker = createPicker(currentClient);
    const orphanPicker = createPicker(orphanClient);
    const current = createNativeVisibilityFixture(
      currentClient,
      new Set(allEfforts),
    );
    const orphan = createNativeVisibilityFixture(
      orphanClient,
      new Set(allEfforts),
    );
    // Both scopes can read the initialized native atom, but only current.scope
    // is actually mounted in the renderer's dependency-provider tree.
    orphan.scope.get.mockImplementation(() => new Set(allEfforts));
    current.webpack.cache.orphan = {
      id: "orphan",
      loaded: true,
      exports: { orphanScope: orphan.scope },
    };
    const harness = createHarness(current.webpack.namespace, {
      reactScope: current.scope,
    });
    try {
      await harness.execute();
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([current.scope]),
      );
      expect(orphan.get).not.toHaveBeenCalled();
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
      });
    } finally {
      harness.dispose();
      currentPicker.dispose();
      orphanPicker.dispose();
      currentClient.clear();
      orphanClient.clear();
    }
  });

  it.each(["unknown_atom", "remote_cache", "different_cache"])(
    "does not certify native visibility without an observed managed picker and exact current cache proof: %s",
    async (boundary) => {
      const client = new QueryClient();
      const otherClient = new QueryClient();
      const picker = createPicker(client);
      const remote =
        boundary === "remote_cache"
          ? createPicker(otherClient, "ssh-host")
          : undefined;
      const native = createNativeVisibilityFixture(
        boundary === "unknown_atom" ? client : otherClient,
        new Set(allEfforts),
      );
      native.webpack.cache.fixture.exports = { pickerClient: client };
      if (boundary === "unknown_atom") delete native.webpack.cache.Q3tq;
      const harness = createHarness(native.webpack.namespace, {
        reactScope: native.scope,
      });
      try {
        await harness.execute();
        expect(picker.efforts()).toEqual(allEfforts);
        expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject(
          {
            // Without the initialized atom there is no native visibility gate
            // to verify. An empty or remote-only current owner has not observed
            // a managed picker yet, so it remains pending rather than being
            // certified by a historical cache that happens to contain all six
            // efforts.
            status: boundary === "unknown_atom" ? "ready" : "pending",
          },
        );
        expect(native.get).not.toHaveBeenCalled();
        expect(native.resolve).not.toHaveBeenCalled();
        expect(native.set).not.toHaveBeenCalled();
        expect(native.watch).not.toHaveBeenCalled();
        expect(remote?.efforts()).toEqual(
          boundary === "remote_cache" ? nativeVisibleEfforts : undefined,
        );
      } finally {
        harness.dispose();
        picker.dispose();
        remote?.dispose();
        client.clear();
        otherClient.clear();
      }
    },
  );

  it.each([false, true])(
    "keeps incomplete native picker owners when status brands warm a mounted RPC scope (blocked first entry: %s)",
    async (blockedFirstEntry) => {
      const client = new QueryClient();
      const picker = createPicker(client);
      const native = createNativeVisibilityFixture(client, new Set(allEfforts));
      const atomScope = {};
      const statusAtom = {
        scope: atomScope,
        kind: "signal-family",
        read() {},
        resolve() {},
      };
      const managerToken = { scope: atomScope, cache: "signal", resolve() {} };
      const manager = new Function(
        'return function(scope,host){const status=scope.get(o.M4,host); if(status.client)return status.client.rpc; throw Error("AppServerManager RPC is unavailable for hostId:");}',
      )();
      const managerFactory = new Function(
        'return function manager(e,t,n){var o=n("status-module"); return function(scope,host){const status=scope.get(o.M4,host); if(status.client)return status.client.rpc; throw Error("AppServerManager RPC is unavailable for hostId:");}}',
      )();
      native.webpack.cache.manager = {
        id: "manager",
        loaded: true,
        exports: { V: manager, p: managerToken },
      };
      native.webpack.cache["status-module"] = {
        id: "status-module",
        loaded: true,
        exports: { M4: statusAtom },
      };
      native.webpack.factories.manager = managerFactory;
      Object.assign(native.scope, {
        scope: atomScope,
        get: vi.fn((token: object) => {
          if (token === statusAtom) return { status: "pending" };
          if (token === native.atom) return native.enabled;
          throw new Error("Unknown fixture atom");
        }),
      });
      const incomplete = {
        chain: {},
        node: { queryClient: null },
        queryClient: client,
        get() {},
        set: vi.fn(),
        watch: vi.fn(),
      };
      const secondEntryUrl = "https://codex.test/assets/348411.fixture.js";
      let settleFirstEntry!: (namespace: object) => void;
      let rejectFirstEntry!: (error: Error) => void;
      const firstEntryImport = new Promise<object>((resolve, reject) => {
        settleFirstEntry = resolve;
        rejectFirstEntry = reject;
      });
      const harness = createHarness(native.webpack.namespace, {
        reactScope: native.scope,
        additionalReactScopes: [incomplete],
        ...(blockedFirstEntry
          ? {
              scripts: [
                { src: entryUrl, type: "module" },
                { src: secondEntryUrl, type: "module" },
              ],
              numericImport: firstEntryImport,
              moduleNamespaces: { [secondEntryUrl]: native.webpack.namespace },
            }
          : {}),
      });
      try {
        await harness.execute();
        expect(harness.state.appServerStatusAtoms).toEqual([statusAtom]);
        if (blockedFirstEntry) {
          expect(harness.importModule).toHaveBeenCalledWith(secondEntryUrl);
          expect(harness.state.webpackPickerDiscoveryPromise).toBeInstanceOf(
            Promise,
          );
          expect(harness.state.nativeReasoningVisibilityAtoms).toEqual([]);
        }
        expect(harness.state.scopedAppServerScopeScanComplete).toBe(true);
        expect(harness.state.scopedAppServerScopeCandidates).toEqual(
          new Set([native.scope, incomplete]),
        );
        expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject(
          {
            status: "unverified",
            nativeVisibilityUnverifiedObserverCount: 1,
          },
        );
        expect(harness.state.appServerClients ?? []).toEqual([]);
        // Same-window, same-fingerprint reinjection may warm only the canonical
        // RPC brand. That subset must not replace a complete native owner set.
        await harness.execute();
        expect(harness.state.scopedAppServerScopeCandidates).toEqual(
          new Set([native.scope, incomplete]),
        );
        expect(harness.state.readCodexModelPickerDiagnostics?.().status).toBe(
          "unverified",
        );
        expect(native.webpack.requireModule).not.toHaveBeenCalled();
        expect(native.webpack.factory).not.toHaveBeenCalled();
        expect(native.resolve).not.toHaveBeenCalled();
        expect(incomplete.set).not.toHaveBeenCalled();
        expect(incomplete.watch).not.toHaveBeenCalled();
        if (blockedFirstEntry) {
          const token = Object.assign(native.atom.scope, {
            __scopeBrand: "AppScope",
            id: Symbol(),
            parent: undefined,
          });
          const provider = installNativeVisibilityProvider(
            native.webpack,
            token,
          );
          const discovery = harness.state.webpackPickerDiscoveryPromise;
          rejectFirstEntry(new Error("Fixture first entry import failed"));
          await discovery;
          expect(harness.state.nativeReasoningVisibilityRequired).toBe(true);
          expect(harness.state.nativeReasoningVisibilityAtoms).toEqual([
            native.atom,
          ]);
          expect(provider).toBeTypeOf("function");
          expect(
            (
              harness.state.nativeReasoningVisibilityProviders as Map<
                object,
                unknown
              >
            ).get(native.atom),
          ).toBe(provider);
        }
      } finally {
        settleFirstEntry({});
        await harness.state.webpackPickerDiscoveryPromise;
        harness.dispose();
        picker.dispose();
        client.clear();
      }
    },
  );

  it("fails closed when a second recognized scope owner is incomplete even though the first cache has known native visibility", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const incomplete = {
      chain: {},
      node: { queryClient: null },
      queryClient: client,
      get() {},
      set: vi.fn(),
      watch: vi.fn(),
    };
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      additionalReactScopes: [incomplete],
    });
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "unverified",
      });
      expect(native.get).not.toHaveBeenCalled();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(incomplete.set).not.toHaveBeenCalled();
      expect(incomplete.watch).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });
  it("keeps native visibility required when the numeric entry import transiently fails but its mounted picker cache is restored", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      importError: true,
    });
    try {
      await harness.execute();
      expect(harness.importModule).toHaveBeenCalledWith(entryUrl);
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.reasoningQueryCaches?.size).toBe(1);
      expect(harness.state.nativeReasoningVisibilityRequired).toBe(true);
      expect(harness.state.nativeReasoningVisibilityAtoms).toEqual([]);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "unverified",
      });
      expect(native.get).not.toHaveBeenCalled();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });
  it("invalidates prepared continuation jobs when a new runtime generation is installed", async () => {
    const state: RuntimeState = {
      codexContinuationJobs: {
        stale: { status: "prepared", threadId: "old-thread" },
      },
    };
    const harness = createHarness({}, { state, scripts: [] });
    try {
      await harness.execute();
      expect(harness.state.codexContinuationJobs).toEqual({});
    } finally {
      harness.dispose();
    }
  });
  it("drops semantic module promises when a new runtime fingerprint sees a new renderer bundle", async () => {
    const state: RuntimeState = {};
    const oldModuleUrl = "https://codex.test/assets/app-shared-old.js";
    const newModuleUrl = "https://codex.test/assets/app-shared-new.js";
    const first = createHarness(
      {},
      {
        state,
        runtimeFingerprint: "old-runtime",
        scripts: [
          { src: entryUrl, type: "module" },
          { src: oldModuleUrl, type: "module" },
        ],
        moduleNamespaces: { [entryUrl]: {}, [oldModuleUrl]: {} },
      },
    );
    try {
      await first.execute();
      expect(first.importModule).toHaveBeenCalledWith(oldModuleUrl);
    } finally {
      first.dispose();
    }
    const second = createHarness(
      {},
      {
        state,
        runtimeFingerprint: "new-runtime",
        scripts: [
          { src: entryUrl, type: "module" },
          { src: newModuleUrl, type: "module" },
        ],
        moduleNamespaces: { [entryUrl]: {}, [newModuleUrl]: {} },
      },
    );
    try {
      await second.execute();
      expect(second.importModule).toHaveBeenCalledWith(newModuleUrl);
    } finally {
      second.dispose();
    }
  });
  it("clears a stale native visibility requirement across fingerprint reinjection when entry scripts disappear", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
      scripts: [],
    });
    harness.state.rendererRuntimeFingerprint = "older-native-runtime";
    harness.state.nativeReasoningVisibilityRequired = true;
    harness.state.nativeReasoningVisibilityAtoms = [native.atom];
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.nativeReasoningVisibilityRequired).toBe(false);
      expect(harness.state.nativeReasoningVisibilityAtoms).toEqual([]);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
      });
      expect(harness.importModule).not.toHaveBeenCalled();
      expect(native.get).not.toHaveBeenCalled();
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });
  it("does not keep a historical all-efforts cache Ready after the current mounted scope replaces its owner", async () => {
    const client = new QueryClient();
    const replacement = new QueryClient();
    const picker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
      });
      native.scope.node.queryClient = replacement;
      expect(client.getQueryCache().getAll()).toHaveLength(1);
      expect(replacement.getQueryCache().getAll()).toHaveLength(0);
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.readCodexModelPickerDiagnostics?.().status).toMatch(
        /^(pending|unverified)$/,
      );
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
      replacement.clear();
    }
  });
  it("ignores an orphaned subscribed cache for readiness after the current scope moves to a healthy replacement cache", async () => {
    const client = new QueryClient();
    const replacement = new QueryClient();
    const oldPicker = createPicker(client);
    const native = createNativeVisibilityFixture(client, new Set(allEfforts));
    const harness = createHarness(native.webpack.namespace, {
      reactScope: native.scope,
    });
    let currentPicker: ReturnType<typeof createPicker> | undefined;
    try {
      await harness.execute();
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
      });
      currentPicker = createPicker(replacement);
      native.scope.node.queryClient = replacement;
      await harness.tick();
      expect(oldPicker.efforts()).toEqual(allEfforts);
      expect(currentPicker.efforts()).toEqual(allEfforts);
      expect(
        harness.state.reasoningQueryCaches?.has(client.getQueryCache()),
      ).toBe(true);
      expect(
        harness.state.reasoningQueryCaches?.has(replacement.getQueryCache()),
      ).toBe(true);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "ready",
        missingMaxModelCount: 0,
        missingUltraModelCount: 0,
      });
      expect(native.resolve).not.toHaveBeenCalled();
      expect(native.set).not.toHaveBeenCalled();
      expect(native.watch).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      oldPicker.dispose();
      currentPicker?.dispose();
      client.clear();
      replacement.clear();
    }
  });
  it("binds an initialized React scope through node.queryClient when all semantic imports fail without invoking its queryClient getter", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const getter = vi.fn(() => {
      throw new Error("Only the stored scope node queryClient is safe to read");
    });
    const scope = {
      chain: {},
      node: { queryClient: client },
      get() {},
      set() {},
      watch() {},
    };
    Object.defineProperty(scope, "queryClient", { get: getter });
    const webpack = createWebpackNamespace({});
    const harness = createHarness(webpack.namespace, { reactScope: scope });
    try {
      expect(picker.efforts()).toEqual(nativeVisibleEfforts);
      await harness.execute();
      expect(picker.efforts()).toEqual(allEfforts);
      expect(harness.state.reasoningQueryCaches?.size).toBe(1);
      expect(getter).not.toHaveBeenCalled();
      expect(webpack.requireModule).not.toHaveBeenCalled();
      expect(harness.state.appServerClients ?? []).toEqual([]);
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it.each([true, false])(
    "preserves canonical empty/unavailable catalog authority through numeric discovery: available=%s",
    async (available) => {
      const client = new QueryClient();
      const picker = createPicker(client);
      const webpack = createWebpackNamespace({ pickerClient: client });
      const harness = createHarness(webpack.namespace, {
        catalog: {
          ...payload(),
          catalogAvailable: available,
          modelNames: [],
          models: [],
        },
      });
      try {
        await harness.execute();
        if (available) {
          expect(picker.data().models).toEqual([]);
          expect(picker.data().defaultModel).toBeUndefined();
          expect(picker.data().hasModelSupportingMaxReasoningEffort).toBe(
            false,
          );
          expect(picker.data().hasModelSupportingUltraReasoningEffort).toBe(
            false,
          );
        } else {
          expect(picker.efforts()).toEqual(nativeVisibleEfforts);
          expect(
            harness.state.readCodexModelPickerDiagnostics?.(),
          ).toMatchObject({
            status: "unverified",
          });
        }
        expect(webpack.requireModule).not.toHaveBeenCalled();
        expect(webpack.factory).not.toHaveBeenCalled();
        expect(harness.state.appServerClients ?? []).toEqual([]);
      } finally {
        harness.dispose();
        picker.dispose();
        client.clear();
      }
    },
  );
  it("backs off capped discovery on idle heartbeats without treating a partial inventory as complete", async () => {
    const url =
      "https://codex.test/assets/app-server-manager-signals-fixture.js";
    const requestClient = {
      hostId: "local",
      sendRequest: vi.fn(async () => ({})),
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    };
    // Exceed the real per-Fiber value budget with a single wide provider.
    const large = Array.from({ length: 2050 }, () => ({}));
    const harness = createHarness(
      {},
      {
        reactScope: large,
        scripts: [{ src: url, type: "module" }],
        moduleNamespaces: { [url]: { requestClient } },
      },
    );
    const now = Date.now();
    const clock = vi.spyOn(Date, "now").mockReturnValue(now);
    try {
      await harness.execute();
      const { state } = harness;
      expect(state.appServerPatchInstalled).toBe(true);
      expect(state.scopedAppServerScopeScan).toMatchObject({
        status: "capped",
        reason: "value_limit",
      });
      const original = state.scopedAppServerScopeLastSettledScan;
      for (let tick = 1; tick < 20; tick++) {
        clock.mockReturnValue(now + tick * 1500);
        await harness.tick();
        expect(state.scopedAppServerScopeLastSettledScan).toBe(original);
        expect(state.scopedAppServerScopeScan?.status).not.toBe("scanning");
        expect(state.scopedAppServerScopeScanComplete).toBe(false);
        expect(state.appServerPatchInstalled).toBe(true);
      }
      clock.mockReturnValue(now + 30000);
      await harness.tick();
      expect(state.scopedAppServerScopesScannedAt).toBe(now + 30000);
      expect(state.scopedAppServerScopeScanComplete).toBe(false);
      state.reactMutationGeneration = Number(state.reactMutationGeneration) + 1;
      clock.mockReturnValue(now + 31500);
      await harness.tick();
      expect(state.scopedAppServerScopesScannedAt).toBe(now + 31500);
      harness.replaceReactRoot({});
      clock.mockReturnValue(now + 33000);
      await harness.tick();
      expect(state.scopedAppServerScopesScannedAt).toBe(now + 33000);
      expect(state.scopedAppServerScopeScanComplete).toBe(true);
    } finally {
      clock.mockRestore();
      harness.dispose();
    }
  });

  it("reports app-server readiness across idle heartbeats only while the hooked client is owned", async () => {
    const url =
      "https://codex.test/assets/app-server-manager-signals-fixture.js";
    const sendRequest = vi.fn(async () => ({}));
    const requestClient = {
      hostId: "local",
      sendRequest,
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    };
    const namespace: { requestClient?: typeof requestClient } = {
      requestClient,
    };
    const harness = createHarness(
      {},
      {
        catalog: {
          ...payload(),
          catalogAvailable: false,
          modelNames: [],
          models: [],
        },
        scripts: [{ src: url, type: "module" }],
        moduleNamespaces: { [url]: namespace },
      },
    );
    try {
      await harness.execute();
      const installed = requestClient.sendRequest;
      expect(installed).not.toBe(sendRequest);
      expect(harness.state.appServerPatchInstalled).toBe(true);

      // Only the heartbeat runs while module discovery is on cooldown.
      harness.state.appServerModuleRetryAt = Infinity;
      await harness.tick();
      expect(requestClient.sendRequest).toBe(installed);
      expect(harness.state.appServerPatchInstalled).toBe(true);

      delete namespace.requestClient;
      await harness.tick();
      expect(requestClient.sendRequest).toBe(installed);
      expect(harness.state.appServerPatchInstalled).toBe(false);

      const replacement = { ...requestClient, sendRequest };
      namespace.requestClient = replacement;
      harness.state.appServerModuleRetryAt = 0;
      await harness.tick();
      expect(replacement.sendRequest).not.toBe(sendRequest);
      expect(harness.state.appServerPatchInstalled).toBe(true);
      expect(harness.state.appServerModuleRetryAt).toBe(0);
      expect(harness.importModule.mock.calls).toEqual([[url]]);
    } finally {
      harness.dispose();
    }
  });

  it("rebinds only current local React request clients on same-fingerprint reinjection during discovery cooldowns", async () => {
    const requestClient = () => ({
      hostId: "local",
      sendRequest: vi.fn(async (..._request: unknown[]) => ({})),
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    });
    const current = requestClient();
    const detached = requestClient();
    const remote = requestClient();
    const fiber = { current, detached, remote };
    const reactContainer = Object.assign(document.createElement("div"), {
      __reactContainer$fixture: fiber,
    });
    const harness = createHarness({}, { reactContainer, scripts: [] });
    const now = Date.now();
    const clock = vi.spyOn(Date, "now").mockReturnValue(now);
    const original = current.sendRequest;
    try {
      expect(await harness.execute()).toMatchObject({
        appServerPatchInstalled: true,
      });
      expect(harness.state.appServerClients).toEqual(
        expect.arrayContaining([current, detached, remote]),
      );
      expect(harness.state.lastReactFullScanAt).toBe(now);
      expect(harness.state.appServerModuleRetryAt).toBe(now + 30000);
      const currentHook = current.sendRequest;
      const detachedHook = detached.sendRequest;
      const remoteHook = remote.sendRequest;
      expect(currentHook).not.toBe(original);

      fiber.detached = requestClient();
      const replacementOriginal = fiber.detached.sendRequest;
      remote.hostId = "ssh-host";
      clock.mockReturnValue(now + 1000);

      expect(await harness.execute()).toMatchObject({
        appServerPatchInstalled: true,
      });
      expect(harness.state.lastReactFullScanAt).toBe(now);
      expect(harness.state.appServerModuleRetryAt).toBe(now + 30000);
      expect(harness.importModule).not.toHaveBeenCalled();
      const rebound = current.sendRequest;
      expect(rebound).not.toBe(currentHook);
      expect(detached.sendRequest).toBe(detachedHook);
      expect(remote.sendRequest).toBe(remoteHook);
      expect(fiber.detached.sendRequest).toBe(replacementOriginal);
      await rebound("thread/list", {});
      expect(original).toHaveBeenCalledTimes(1);

      await harness.tick();
      expect(current.sendRequest).toBe(rebound);
      expect(harness.state.appServerPatchInstalled).toBe(true);

      fiber.current = requestClient();
      await harness.tick();
      expect(harness.state.appServerPatchInstalled).toBe(false);
    } finally {
      clock.mockRestore();
      harness.dispose();
    }
  });

  it("upgrades a legacy request wrapper without stacking it", async () => {
    const original = vi.fn(async (..._request: unknown[]) => ({ ok: true }));
    const rememberCodexUserTurnAction = vi.fn();
    const normalizeAppServerRequestParams = (_method: string, params: object) =>
      params;
    const appServerMethod = (method: string, _params: object) => method;
    const patchAppServerResult = (_method: string, result: { ok: boolean }) =>
      result;
    const legacy = async function ccSwitchPatchedSendRequest(
      method: string,
      params: object,
      options?: object,
    ) {
      rememberCodexUserTurnAction(method, params);
      const normalizedParams = normalizeAppServerRequestParams(method, params);
      const result = await original(method, normalizedParams, options);
      return patchAppServerResult(appServerMethod(method, params), result);
    };
    const requestClient = {
      hostId: "local",
      sendRequest: legacy,
      __ccSwitchOriginalSendRequest: original,
      __ccSwitchModelRequestPatch: "13",
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    };
    const reactContainer = Object.assign(document.createElement("div"), {
      __reactContainer$fixture: { requestClient },
    });
    const harness = createHarness({}, { reactContainer, scripts: [] });
    try {
      expect(await harness.execute()).toMatchObject({
        appServerPatchInstalled: true,
      });
      expect(requestClient.sendRequest).not.toBe(legacy);
      await expect(
        requestClient.sendRequest("thread/list", {}),
      ).resolves.toEqual({
        ok: true,
      });
      expect(original).toHaveBeenCalledTimes(1);
      expect(rememberCodexUserTurnAction).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
    }
  });

  it.each([false, true])(
    "preserves the replacement transport on a retained React request client (legacy namesake: %s)",
    async (legacyNamesake) => {
      const original = vi.fn(async (..._request: unknown[]) => ({}));
      const replacement = vi.fn(async (..._request: unknown[]) => ({
        ok: true,
      }));
      const transport = legacyNamesake
        ? async function ccSwitchPatchedSendRequest(
            method: string,
            params: object,
            options?: object,
          ) {
            return replacement(method, params, options);
          }
        : replacement;
      const initialTransport: (
        method: string,
        params: object,
        options?: object,
      ) => Promise<object> = original;
      const requestClient = {
        hostId: "local",
        sendRequest: initialTransport,
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      };
      const reactContainer = Object.assign(document.createElement("div"), {
        __reactContainer$fixture: { requestClient },
      });
      const harness = createHarness({}, { reactContainer, scripts: [] });
      const now = Date.now();
      const clock = vi.spyOn(Date, "now").mockReturnValue(now);
      try {
        expect(await harness.execute()).toMatchObject({
          appServerPatchInstalled: true,
        });
        expect(requestClient.sendRequest).not.toBe(original);

        if (legacyNamesake)
          Object.assign(requestClient, { __ccSwitchModelRequestPatch: "13" });
        requestClient.sendRequest = transport;
        clock.mockReturnValue(now + 1000);
        expect(await harness.execute()).toMatchObject({
          appServerPatchInstalled: false,
        });
        expect(requestClient.sendRequest).toBe(transport);

        clock.mockReturnValue(now + 31000);
        await harness.tick();
        expect(harness.state.appServerPatchInstalled).toBe(true);
        expect(requestClient.sendRequest).not.toBe(transport);
        await expect(
          requestClient.sendRequest("thread/list", {}),
        ).resolves.toEqual({ ok: true });
        expect(replacement).toHaveBeenCalledTimes(1);
        expect(original).not.toHaveBeenCalled();
      } finally {
        clock.mockRestore();
        harness.dispose();
      }
    },
  );

  it("isolates throwing host accessors on a retained React request client", async () => {
    const requestClient = () => ({
      hostId: "local",
      sendRequest: vi.fn(async () => ({})),
      getCompatibleThreadSortKey() {},
      supportsPaginatedThreadHistory() {},
    });
    const breaksBeforeReinjection = requestClient();
    const breaksBeforeHeartbeat = requestClient();
    const healthy = requestClient();
    const fiber = { breaksBeforeReinjection, breaksBeforeHeartbeat, healthy };
    const reactContainer = Object.assign(document.createElement("div"), {
      __reactContainer$fixture: fiber,
    });
    const harness = createHarness({}, { reactContainer, scripts: [] });
    const now = Date.now();
    const clock = vi.spyOn(Date, "now").mockReturnValue(now);
    const unreadableHost = {
      get() {
        throw new Error("Host identity is unavailable");
      },
    };
    try {
      expect(await harness.execute()).toMatchObject({
        appServerPatchInstalled: true,
      });
      expect(harness.state.appServerClients).toEqual([
        breaksBeforeReinjection,
        breaksBeforeHeartbeat,
        healthy,
      ]);
      const invalidHook = breaksBeforeReinjection.sendRequest;
      const healthyHook = healthy.sendRequest;
      Object.defineProperty(breaksBeforeReinjection, "hostId", unreadableHost);

      clock.mockReturnValue(now + 1000);
      expect(await harness.execute()).toMatchObject({
        appServerPatchInstalled: true,
      });
      expect(breaksBeforeReinjection.sendRequest).toBe(invalidHook);
      expect(healthy.sendRequest).not.toBe(healthyHook);

      Object.defineProperty(breaksBeforeHeartbeat, "host_id", unreadableHost);
      await harness.tick();
      expect(harness.state.appServerPatchInstalled).toBe(true);

      fiber.healthy = requestClient();
      await harness.tick();
      expect(harness.state.appServerPatchInstalled).toBe(false);
    } finally {
      clock.mockRestore();
      harness.dispose();
    }
  });

  it("rejects foreign semantic-name fallback assets before fetching or importing their valid-looking exports", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const request = vi.fn();
    const foreignModule = {
      pickerClient: client,
      requestClient: {
        hostId: "local",
        sendRequest: request,
        getCompatibleThreadSortKey() {},
        supportsPaginatedThreadHistory() {},
      },
    };
    const foreignUrls = [
      "https://foreign.test/assets/app-shared-fixture.js",
      "https://foreign.test/assets/app-server-manager-signals-fixture.js",
    ];
    const harness = createHarness(
      {},
      {
        scripts: foreignUrls.map((src) => ({ src, type: "module" })),
        moduleNamespaces: Object.fromEntries(
          foreignUrls.map((url) => [url, foreignModule]),
        ),
      },
    );
    try {
      await harness.execute();
      const foreignCalls = (calls: unknown[][]) =>
        calls
          .map(([url]) => String(url))
          .filter((url) => new URL(url).origin === "https://foreign.test");
      expect({
        imports: foreignCalls(harness.importModule.mock.calls),
        fetches: foreignCalls(harness.fetch.mock.calls),
      }).toEqual({ imports: [], fetches: [] });
      expect(picker.efforts()).toEqual(nativeVisibleEfforts);
      expect(harness.state.reasoningQueryCaches?.size ?? 0).toBe(0);
      expect(harness.state.appServerClients ?? []).toEqual([]);
      expect(harness.state.appServerPatchInstalled).not.toBe(true);
      expect(request).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });
  it("does not authorize a semantic URL in a non-executable script element", async () => {
    const semanticUrl = "https://codex.test/assets/app-shared-plain.fixture.js";
    const harness = createHarness(
      {},
      {
        scripts: [{ src: semanticUrl, type: "text/plain" }],
        moduleNamespaces: { [semanticUrl]: {} },
      },
    );
    try {
      await harness.execute();
      expect(harness.importModule).not.toHaveBeenCalled();
      expect(harness.fetch).not.toHaveBeenCalled();
      expect(harness.state.appServerPatchInstalled).not.toBe(true);
    } finally {
      harness.dispose();
    }
  });

  it("does not authorize imports from a loaded entry's unused dependency strings", async () => {
    const scriptUrl = "https://codex.test/assets/index-fixture.js";
    const lazyUrl = "https://codex.test/assets/app-shared-never-executed.js";
    const harness = createHarness(
      {},
      {
        scripts: [{ src: scriptUrl, type: "module" }],
        fetchSources: {
          [scriptUrl]: 'const lazyChunks=["./app-shared-never-executed.js"];',
        },
        moduleNamespaces: { [lazyUrl]: {} },
      },
    );
    try {
      await harness.execute();
      expect(harness.importModule).not.toHaveBeenCalledWith(lazyUrl);
      expect(harness.fetch).not.toHaveBeenCalled();
      expect(harness.state.appServerPatchInstalled).not.toBe(true);
    } finally {
      harness.dispose();
    }
  });

  it("does not import a semantic module found only in a performance resource entry", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const asyncUrl =
      "https://codex.test/assets/async/app-shared-unexecuted.fixture.js";
    const asyncModule = { pickerClient: client };
    const harness = createHarness(
      {},
      {
        scripts: [{ src: entryUrl, type: "module" }],
        performanceEntries: [asyncUrl],
        moduleNamespaces: { [asyncUrl]: asyncModule },
      },
    );
    try {
      await harness.execute();
      expect(harness.importModule).not.toHaveBeenCalledWith(asyncUrl);
      expect(harness.fetch).not.toHaveBeenCalledWith(asyncUrl);
      expect(harness.state.reasoningQueryCaches?.size ?? 0).toBe(0);
      expect(harness.state.appServerPatchInstalled).not.toBe(true);
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });

  it("leaves the picker unverified instead of importing a foreign or unexecuted async numeric bundle", async () => {
    const client = new QueryClient();
    const picker = createPicker(client);
    const webpack = createWebpackNamespace({ pickerClient: client });
    const harness = createHarness(webpack.namespace, {
      scripts: [
        {
          src: "https://foreign.test/assets/348410.fixture.js",
          type: "module",
        },
        {
          src: "https://codex.test/assets/async/24191.fixture.js",
          type: "module",
        },
        { src: entryUrl, type: "text/javascript" },
      ],
    });
    try {
      await harness.execute();
      expect(picker.efforts()).toEqual(nativeVisibleEfforts);
      expect(harness.importModule).not.toHaveBeenCalled();
      expect(harness.state.reasoningQueryCaches?.size ?? 0).toBe(0);
      expect(harness.state.readCodexModelPickerDiagnostics?.()).toMatchObject({
        status: "pending",
        pickerObserverCount: 0,
      });
      expect(harness.state.appServerClients ?? []).toEqual([]);
      expect(webpack.requireModule).not.toHaveBeenCalled();
      expect(webpack.factory).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      picker.dispose();
      client.clear();
    }
  });
});
