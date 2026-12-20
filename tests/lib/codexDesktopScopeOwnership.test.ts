import { readFileSync } from "node:fs";
import path from "node:path";
import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

const resource = (name: string) =>
  readFileSync(
    path.resolve(process.cwd(), "src-tauri/src/resources/codex_desktop", name),
    "utf8",
  );
const discoveryCore = resource("client_discovery.js");
const modelCore = resource("model_picker_core.js");
const requestNormalization = resource("app_server_request_normalization.js");
const modelListScope = resource("app_server_model_list_scope.js");
const renderer = resource("renderer_runtime.js");
const heartbeatStart = renderer.indexOf(
  "  let rebindRetainedRequestClients = true;",
);
const heartbeatEnd = renderer.indexOf(
  "  const patchMcpModelResponseData = ",
  heartbeatStart,
);
if (heartbeatStart < 0 || heartbeatEnd < 0)
  throw new Error("The production picker heartbeat could not be located");
const heartbeat = renderer.slice(heartbeatStart, heartbeatEnd);
const requestPatchStart = renderer.indexOf(
  "  const currentAppServerOriginalRequest = ",
);
const requestPatchEnd = renderer.indexOf(
  "  const reactRootValue = ",
  requestPatchStart,
);
if (requestPatchStart < 0 || requestPatchEnd < 0)
  throw new Error("The production request patch could not be located");
const requestPatch = renderer.slice(requestPatchStart, requestPatchEnd);
const initialScanDeclaration = renderer.match(
  /^  let initialUsageLimitScanPending\s*=[\s\S]*?;\r?$/m,
)?.[0];
const initialScanPromiseDeclaration = renderer.match(
  /^  let initialUsageLimitScanPromise\s*=\s*null;\r?$/m,
)?.[0];
const initialScanFunctionStart = renderer.indexOf(
  "  const scanInitialUsageLimitIfReady = () => {",
);
const initialScanFunctionEnd = renderer.indexOf(
  "\n  };",
  initialScanFunctionStart,
);
if (
  !initialScanDeclaration ||
  !initialScanPromiseDeclaration ||
  initialScanFunctionStart < 0 ||
  initialScanFunctionEnd < 0
)
  throw new Error(
    "The production initial usage-limit scan could not be located",
  );
const initialUsageLimitScan = `${initialScanDeclaration}\n${initialScanPromiseDeclaration}\n${renderer.slice(
  initialScanFunctionStart,
  initialScanFunctionEnd + "\n  };".length,
)}`;

const efforts = ["low", "medium", "high", "xhigh", "max", "ultra"];
const key = ["models", "list", "local", "chatgpt", 100, "router"];
type Scope = {
  chain: object;
  node: object;
  get: (host: string) => unknown;
  set: () => void;
  watch: () => void;
  readonly queryClient: QueryClient;
};
type State = Record<string, unknown> & {
  scopedAppServerScopes?: Set<Scope>;
  scopedAppServerScopeCandidates?: Set<Scope>;
  scopedAppServerDiscoveryPromise?: Promise<unknown>;
  reasoningQueryCaches?: Map<object, { dispose?: () => void }>;
  reasoningObserverPrototypes?: Map<object, { dispose: () => void }>;
};
type Api = {
  patchCodexScopedAppServerClients: (module: object) => Promise<number>;
  installAppServerPatch: () => Promise<void>;
  scanInitialUsageLimitIfReady: () => void;
};
class RequestClient {
  hostId = "local";
  constructor(readonly id: string) {}
  sendRequest() {}
  getCompatibleThreadSortKey() {}
  supportsPaginatedThreadHistory() {}
}
class Registry {
  scope: Scope;
  constructor(scope: Scope) {
    this.scope = scope;
  }
  getForHostId(host: string) {
    return this.scope.get(host);
  }
  getAll() {}
  getDefault() {}
  getImplForHostId() {}
}
class SecondaryRegistry {
  scope: Scope;
  constructor(scope: Scope) {
    this.scope = scope;
  }
  getForHostId(host: string) {
    return this.scope.get(`${host}-secondary`);
  }
  getAll() {}
  getDefault() {}
  getImplForHostId() {}
}
const createScope = (
  client: () => QueryClient,
  get: Scope["get"] = () => null,
): Scope => ({
  chain: {},
  node: {},
  get,
  set() {},
  watch() {},
  get queryClient() {
    return client();
  },
});
const createHarness = (
  root: Record<string, unknown> | undefined,
  options: {
    state?: State;
    realProjection?: boolean;
    module?: object;
    yieldDiscovery?: () => Promise<void>;
    observeRecovery?: boolean;
    localClients?: () => unknown[];
  } = {},
) => {
  const state: State = {
    payload: {
      modelProvider: "router",
      catalogAvailable: true,
      modelNames: ["sol"],
      models: [{ model: "sol", supported_reasoning_levels: efforts }],
    },
    appServerModuleRetryAt: Infinity,
    reactInitialDiscoveryCompleted: true,
    lastReactFullScanAt: Date.now(),
    pendingReactNodes: new Set(),
    historyManagerCandidates: new Set(),
    reasoningQueryCaches: new Map(),
    ...options.state,
  };
  const projection = new Function(
    "state",
    `${modelCore}\nreturn { patchCodexModelReasoningQueryCache, patchCodexModelReasoningQueryObserverPrototype };`,
  )(state) as {
    patchCodexModelReasoningQueryCache: (
      cache: ReturnType<QueryClient["getQueryCache"]>,
    ) => boolean;
    patchCodexModelReasoningQueryObserverPrototype: (value: object) => boolean;
  };
  const patchCache = vi.fn(
    (cache: ReturnType<QueryClient["getQueryCache"]>) => {
      if (options.realProjection)
        return projection.patchCodexModelReasoningQueryCache(cache);
      state.reasoningQueryCaches!.set(cache, {});
      return true;
    },
  );
  const patchRequest = vi.fn();
  const recordFailure = vi.fn();
  const api = new Function(
    "state",
    "recoveryOnly",
    "observeRecovery",
    "codexContinuationLocalClients",
    "window",
    "document",
    "patchCodexModelReasoningQueryCache",
    "patchCodexModelReasoningQueryObserverPrototype",
    "observeRequestPatch",
    "captureCodexNativeUsageLimitTurnStart",
    "recordFailure",
    "monotonicNow",
    "yieldReactDiscovery",
    "installationIsCurrent",
    "loadAppModule",
    "discoverCodexWebpackModelPicker",
    "installReactRootObserver",
    "patchReactAppServerClients",
    "initialReactNodes",
    "drainPendingReactNodes",
    "scheduleHistoryLineageHydration",
    "rendererRuntimeFingerprint",
    `${requestNormalization}
${modelListScope}
${discoveryCore}
const {
  patchRequestClient: applyRequestPatch,
  currentAppServerOriginalRequest,
  updateAppServerPatchReadiness,
} = (() => {
${requestPatch}
  return { patchRequestClient, currentAppServerOriginalRequest, updateAppServerPatchReadiness };
})();
const patchRequestClient = (client) => {
  observeRequestPatch(client);
  return applyRequestPatch(client);
};
${initialUsageLimitScan}
${heartbeat}
return { patchCodexScopedAppServerClients, installAppServerPatch, scanInitialUsageLimitIfReady };`,
  )(
    state,
    false,
    options.observeRecovery ?? false,
    options.localClients ?? (() => []),
    { __codexRoot: { _internalRoot: { current: root } } },
    { getElementById: () => null },
    patchCache,
    options.realProjection
      ? projection.patchCodexModelReasoningQueryObserverPrototype
      : () => true,
    patchRequest,
    () => {},
    recordFailure,
    () => 0,
    options.yieldDiscovery ?? (async () => {}),
    () => true,
    async (name: string) =>
      name === "app-shared-" ? (options.module ?? {}) : {},
    async () => {
      state.nativeReasoningVisibilityAtoms = [];
      state.nativeReasoningVisibilityProviders = new Map();
      return [];
    },
    () => {},
    async () => 0,
    () => [],
    () => [],
    () => {},
    "ownership-test",
  ) as Api;
  return {
    state,
    api,
    patchCache,
    patchRequest,
    recordFailure,
    dispose: () => {
      for (const entry of state.reasoningObserverPrototypes?.values() ?? [])
        entry.dispose();
      for (const entry of state.reasoningQueryCaches?.values() ?? [])
        entry.dispose?.();
    },
  };
};

describe("Codex Desktop scope ownership and production heartbeat", () => {
  afterEach(() => vi.useRealTimers());

  it("retains the production initial scan until a verified local client is ready and collects only once", async () => {
    const collect = vi.fn(async () => ({ complete: true, candidates: [] }));
    let localClients: unknown[] = [];
    const discoverLocalClients = vi.fn(() => localClients);
    const harness = createHarness(undefined, {
      observeRecovery: true,
      localClients: discoverLocalClients,
      state: { collectCodexNativeUsageLimitCandidates: collect },
    });
    try {
      harness.api.scanInitialUsageLimitIfReady();
      expect(discoverLocalClients).toHaveBeenCalledTimes(1);
      expect(collect).not.toHaveBeenCalled();
      localClients = [new RequestClient("verified-local")];
      harness.api.scanInitialUsageLimitIfReady();
      expect(discoverLocalClients).toHaveBeenCalledTimes(2);
      expect(collect).toHaveBeenCalledTimes(1);
      harness.api.scanInitialUsageLimitIfReady();
      expect(discoverLocalClients).toHaveBeenCalledTimes(2);
      expect(collect).toHaveBeenCalledTimes(1);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
    }
  });

  it("retries the initial scan after the renderer loses its native source", async () => {
    let failFirstScan = true;
    const collect = vi.fn(async () => {
      if (failFirstScan) {
        failFirstScan = false;
        return null;
      }
      return { complete: true, candidates: [] };
    });
    const localClients = vi.fn(() => [new RequestClient("verified-local")]);
    const harness = createHarness(undefined, {
      observeRecovery: true,
      localClients,
      state: { collectCodexNativeUsageLimitCandidates: collect },
    });
    try {
      harness.api.scanInitialUsageLimitIfReady();
      await Promise.resolve();
      await Promise.resolve();
      expect(collect).toHaveBeenCalledTimes(1);

      harness.api.scanInitialUsageLimitIfReady();
      expect(collect).toHaveBeenCalledTimes(2);
      await Promise.resolve();
      await Promise.resolve();
      harness.api.scanInitialUsageLimitIfReady();
      expect(collect).toHaveBeenCalledTimes(2);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
    }
  });

  it("does not schedule an initial usage scan for a normal catalog-only heartbeat", () => {
    const collect = vi.fn(async () => null);
    const localClients = vi.fn(() => [new RequestClient("verified-local")]);
    const harness = createHarness(undefined, {
      localClients,
      state: { collectCodexNativeUsageLimitCandidates: collect },
    });
    try {
      harness.api.scanInitialUsageLimitIfReady();
      expect(localClients).not.toHaveBeenCalled();
      expect(collect).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
    }
  });

  it("binds a function-valued node through its own queryClient slot without invoking the scope getter", async () => {
    const client = new QueryClient();
    const node = Object.assign(() => {}, { queryClient: client });
    const getter = vi.fn(() => {
      throw new Error("The legacy scope getter must not run");
    });
    const scope = {
      chain: {},
      node,
      get() {},
      set() {},
      watch() {},
    };
    Object.defineProperty(scope, "queryClient", { get: getter });
    const harness = createHarness({ dependencies: { scope } });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.patchCache).toHaveBeenCalledTimes(1);
      expect(getter).not.toHaveBeenCalled();
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it.each([false, true])(
    "observes independent manager replacement when request clients initially share identity: %s",
    async (initiallyShared) => {
      const client = new QueryClient();
      const first = { requestClient: new RequestClient("first") };
      const second = {
        requestClient: initiallyShared
          ? first.requestClient
          : new RequestClient("second"),
      };
      const a = createScope(
        () => client,
        () => first,
      );
      const b = createScope(
        () => client,
        () => second,
      );
      const harness = createHarness({ dependencies: { first: a, second: b } });
      try {
        await harness.api.patchCodexScopedAppServerClients({ Registry });
        harness.patchRequest.mockClear();
        harness.patchCache.mockClear();
        second.requestClient = new RequestClient("second-replaced");
        await harness.api.patchCodexScopedAppServerClients({ Registry });
        expect(harness.patchRequest).toHaveBeenCalledWith(second.requestClient);
        expect(harness.patchRequest).toHaveBeenCalledTimes(2);
        expect(harness.patchCache).toHaveBeenCalledTimes(1);
        expect(harness.recordFailure).not.toHaveBeenCalled();
      } finally {
        harness.dispose();
        client.clear();
      }
    },
  );

  it("checks every registry class before collapsing shared-cache scopes", async () => {
    const client = new QueryClient();
    const common = { requestClient: new RequestClient("common") };
    const first = { requestClient: new RequestClient("first-secondary") };
    const second = { requestClient: new RequestClient("second-secondary") };
    const a = createScope(
      () => client,
      (host) => (host === "local" ? common : first),
    );
    const b = createScope(
      () => client,
      (host) => (host === "local" ? common : second),
    );
    const harness = createHarness({ dependencies: { first: a, second: b } });
    try {
      await harness.api.patchCodexScopedAppServerClients({
        Registry,
        SecondaryRegistry,
      });
      harness.patchRequest.mockClear();
      second.requestClient = new RequestClient("second-secondary-replaced");
      await harness.api.installAppServerPatch();
      expect(harness.patchRequest).toHaveBeenCalledWith(second.requestClient);
      expect(harness.patchRequest).toHaveBeenCalledTimes(3);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("restores Max before a full rescan when a registry-free alias changes its client", async () => {
    vi.useFakeTimers();
    const shared = new QueryClient();
    const picker = new QueryClient();
    let current = shared;
    const a = createScope(() => shared);
    const b = createScope(() => current);
    const harness = createHarness(
      { dependencies: { first: a, second: b } },
      { realProjection: true },
    );
    let observer: { destroy: () => void } | undefined;
    let unsubscribe = () => {};
    try {
      await harness.api.patchCodexScopedAppServerClients({ QueryObserver });
      current = picker;
      const raw = {
        data: [
          {
            model: "sol",
            supportedReasoningEfforts: efforts.map((reasoningEffort) => ({
              reasoningEffort,
              description: reasoningEffort,
            })),
          },
        ],
      };
      picker.setQueryData(key, raw);
      const mounted = new QueryObserver(picker, {
        queryKey: key,
        enabled: false,
        select: (value: typeof raw) => ({
          models: value.data.map((row) => ({
            ...row,
            supportedReasoningEfforts: row.supportedReasoningEfforts.filter(
              (level) => level.reasoningEffort !== "max",
            ),
          })),
        }),
      });
      observer = mounted;
      const updates: string[][] = [];
      unsubscribe = mounted.subscribe((result) => {
        updates.push(
          result.data!.models[0].supportedReasoningEfforts.map(
            (level) => level.reasoningEffort,
          ),
        );
      });
      const stops = () =>
        mounted
          .getCurrentResult()
          .data!.models[0].supportedReasoningEfforts.map(
            (level) => level.reasoningEffort,
          );
      expect(stops()).not.toContain("max");
      vi.advanceTimersByTime(1500);
      await harness.api.installAppServerPatch();
      expect(stops()).toEqual(efforts);
      expect(updates).toContainEqual(efforts);
      expect(picker.getQueryData(key)).toBe(raw);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      unsubscribe();
      observer?.destroy();
      harness.dispose();
      shared.clear();
      picker.clear();
    }
  });

  it("completes the bounded scope scan for a renderer tree just above the former limit", async () => {
    const client = new QueryClient();
    const scope = createScope(() => client);
    const root: Record<string, unknown> = { dependencies: { scope } };
    let fiber = root;
    for (let depth = 0; depth < 26_001; depth += 1) {
      fiber.child = {};
      fiber = fiber.child as Record<string, unknown>;
    }
    fiber.dependencies = { scope };
    const harness = createHarness(root, {
      state: {
        scopedAppServerScopeCandidates: new Set(),
        scopedAppServerScopeScanComplete: false,
      },
    });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeScanComplete).toBe(true);
      expect(harness.state.scopedAppServerScopeScan).toMatchObject({
        status: "complete",
        visitedFiberCount: 26_002,
        fiberLimit: 30000,
        scopeCount: 1,
      });
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([scope]),
      );
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("keeps 691 lightweight alias owners while patching one cache per heartbeat", async () => {
    const client = new QueryClient();
    const reads = Array.from({ length: 691 }, () => vi.fn(() => client));
    const scopes = reads.map((read) => createScope(read));
    const root: Record<string, unknown> = {};
    let fiber = root;
    for (const scope of scopes) {
      fiber.dependencies = { memoizedValue: scope };
      fiber.child = {};
      fiber = fiber.child as Record<string, unknown>;
    }
    const harness = createHarness(root, {
      state: { scopedAppServerScopes: new Set(scopes) },
    });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopes?.size).toBe(1);
      expect(harness.state.scopedAppServerScopeCandidates?.size).toBe(691);
      expect(harness.patchCache).toHaveBeenCalledTimes(1);
      for (const read of reads) {
        expect(read).toHaveBeenCalledTimes(1);
        read.mockClear();
      }
      harness.patchCache.mockClear();
      for (let pass = 0; pass < 5; pass += 1)
        await harness.api.installAppServerPatch();
      for (const read of reads) expect(read).toHaveBeenCalledTimes(5);
      expect(harness.patchCache).toHaveBeenCalledTimes(5);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("deduplicates by cache identity across separate clients and heartbeat paths", async () => {
    const first = new QueryClient();
    const second = new QueryClient({ queryCache: first.getQueryCache() });
    const a = createScope(() => first);
    const b = createScope(() => second);
    const harness = createHarness(
      { dependencies: { first: a, second: b } },
      { state: { appServerModuleRetryAt: 0 } },
    );
    try {
      await harness.api.installAppServerPatch();
      await harness.state.scopedAppServerDiscoveryPromise;
      expect(harness.patchCache).toHaveBeenCalledTimes(1);
      expect(harness.state.scopedAppServerScopes?.size).toBe(1);
      expect(harness.state.scopedAppServerScopeCandidates?.size).toBe(2);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      first.clear();
      second.clear();
    }
  });

  it("removes unmounted alias owners after a complete scope rescan", async () => {
    vi.useFakeTimers();
    const client = new QueryClient();
    const first = createScope(() => client);
    const secondRead = vi.fn(() => client);
    const second = createScope(secondRead);
    const root: Record<string, unknown> = { dependencies: { first, second } };
    const harness = createHarness(root);
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      root.dependencies = { first };
      vi.advanceTimersByTime(30_001);
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([first]),
      );
      secondRead.mockClear();
      await harness.api.installAppServerPatch();
      expect(secondRead).not.toHaveBeenCalled();
      expect(harness.patchCache).toHaveBeenCalledTimes(3);
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("clears all scope owners after a complete empty scan but retains registered caches", async () => {
    vi.useFakeTimers();
    const client = new QueryClient();
    const read = vi.fn(() => client);
    const scope = createScope(read);
    const root: Record<string, unknown> = { dependencies: { scope } };
    const harness = createHarness(root);
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      root.dependencies = {};
      vi.advanceTimersByTime(30_001);
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(new Set());
      expect(harness.state.scopedAppServerScopes).toEqual(new Set());
      read.mockClear();
      harness.patchCache.mockClear();
      await harness.api.installAppServerPatch();
      expect(read).not.toHaveBeenCalled();
      expect(harness.patchCache).toHaveBeenCalledTimes(1);
      expect(harness.patchCache).toHaveBeenCalledWith(client.getQueryCache());
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("keeps restoration caches but not complete ownership after a scan is invalidated", async () => {
    const oldClient = new QueryClient();
    const newClient = new QueryClient();
    const oldScope = createScope(() => oldClient);
    const newScope = createScope(() => newClient);
    const root: Record<string, unknown> = { dependencies: { scope: newScope } };
    let child = root;
    for (let index = 0; index < 150; index += 1) {
      const next = {};
      child.child = next;
      child = next;
    }
    let invalidate = true;
    const state: State = {
      scopedAppServerScopeCandidates: new Set([oldScope]),
      reasoningQueryCaches: new Map([[oldClient.getQueryCache(), {}]]),
      reactMutationGeneration: 0,
    };
    const harness = createHarness(root, {
      state,
      yieldDiscovery: async () => {
        if (invalidate) {
          harness.state.reactMutationGeneration = 1;
          invalidate = false;
        }
      },
    });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeScanComplete).toBe(false);
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([oldScope, newScope]),
      );
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeScanComplete).toBe(true);
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([newScope]),
      );
      expect(
        harness.state.reasoningQueryCaches?.has(oldClient.getQueryCache()),
      ).toBe(true);
      expect(
        harness.state.reasoningQueryCaches?.has(newClient.getQueryCache()),
      ).toBe(true);
    } finally {
      harness.dispose();
      oldClient.clear();
      newClient.clear();
    }
  });

  it("preserves lightweight scope owners while renderer roots are unavailable", async () => {
    const client = new QueryClient();
    const scope = createScope(() => client);
    const harness = createHarness(undefined, {
      state: { scopedAppServerScopes: new Set([scope]) },
    });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([scope]),
      );
      expect(harness.state.scopedAppServerScopes).toEqual(new Set([scope]));
      expect(harness.state.scopedAppServerScopeScan).toMatchObject({
        status: "root_unavailable",
        visitedFiberCount: 0,
        fiberLimit: 30000,
        scopeCount: 1,
      });
      expect(harness.patchCache).toHaveBeenCalledTimes(1);
    } finally {
      harness.dispose();
      client.clear();
    }
  });

  it("preserves unseen owners when a capped scan finds another usable scope", async () => {
    const first = new QueryClient();
    const second = new QueryClient();
    const unseen = createScope(() => first);
    const visible = createScope(() => second);
    const root: Record<string, unknown> = { dependencies: { scope: visible } };
    let fiber = root;
    for (let depth = 0; depth < 30_001; depth += 1) {
      fiber.child = {};
      fiber = fiber.child as Record<string, unknown>;
    }
    fiber.dependencies = { scope: unseen };
    const harness = createHarness(root, {
      state: { scopedAppServerScopes: new Set([unseen]) },
    });
    try {
      await harness.api.patchCodexScopedAppServerClients({});
      expect(harness.state.scopedAppServerScopeCandidates).toEqual(
        new Set([unseen, visible]),
      );
      expect(harness.state.scopedAppServerScopeScan).toMatchObject({
        status: "capped",
        visitedFiberCount: 30000,
        fiberLimit: 30000,
        scopeCount: 2,
      });
      expect(harness.patchCache).toHaveBeenCalledTimes(2);
      expect(harness.recordFailure).not.toHaveBeenCalled();
    } finally {
      harness.dispose();
      first.clear();
      second.clear();
    }
  });
});
